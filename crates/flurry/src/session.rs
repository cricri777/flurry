use crate::config::{self, Connection};
use crate::trace;
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::process::Command;
use std::sync::Mutex;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

const APP: (&str, &str) = ("flurry", "0.1.0");

pub struct Session {
    http: reqwest::Client,
    base: String,
    token: String,
    /// Request id and SQL of the statement in flight.
    running: Mutex<Option<(String, String)>>,
}

/// What the timing log says about one statement.
#[derive(Default)]
struct Stats {
    server: std::time::Duration,
    chunks: usize,
    polls: u32,
    retries: u32,
    query_id: String,
}

/// Result rows as strings, with column names lowercased.
pub struct Rows {
    pub cols: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
}

impl Rows {
    pub fn get(&self, row: usize, col: &str) -> Option<String> {
        let i = self.cols.iter().position(|c| c == col)?;
        self.rows[row][i].clone()
    }

    /// A timestamp column as `YYYY-MM-DD HH:MM:SS` UTC instead of Snowflake's epoch seconds.
    pub fn time(&self, row: usize, col: &str) -> Option<String> {
        self.get(row, col).map(|v| format_epoch(&v))
    }
}

/// Formats Snowflake's `1700000000.123000000` (optionally followed by a zone offset) as UTC;
/// anything that is not epoch seconds is returned as is.
pub fn format_epoch(v: &str) -> String {
    let secs = v.split_whitespace().next().unwrap_or(v);
    let whole = secs.split_once('.').map_or(secs, |(w, _)| w);
    let Ok(t) = whole.parse::<i64>() else {
        return v.to_string();
    };
    let (days, rem) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn rid() -> String {
    Uuid::new_v4().to_string()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

const POLL_INTERVAL: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(10)
} else {
    std::time::Duration::from_secs(2)
};

fn is_in_progress(v: &Value) -> bool {
    matches!(v["code"].as_str(), Some("333333" | "333334"))
}

fn check(v: &Value) -> Result<&Value, String> {
    if v["success"].as_bool() == Some(true) {
        Ok(&v["data"])
    } else {
        Err(v["message"]
            .as_str()
            .unwrap_or("Snowflake request failed")
            .into())
    }
}

// Read-only guard: only SHOW and SELECT are ever executed.
fn guard(sql: &str) -> Result<(), String> {
    let first = sql
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    if first == "SHOW" || first == "SELECT" {
        Ok(())
    } else {
        Err("Read-only: statement rejected".into())
    }
}

// Returns (account name, user, base URL) for a connection.
fn endpoint(c: &Connection) -> Result<(String, String, String), String> {
    let account = c.get("account").ok_or("Missing 'account' in connection")?;
    let user = c.get("user").ok_or("Missing 'user' in connection")?;
    let name = account.split('.').next().unwrap_or(account).to_string();
    let base = format!(
        "https://{}.snowflakecomputing.com",
        account.to_ascii_lowercase()
    );
    Ok((name, user.clone(), base))
}

// One cache file per account/user/role/warehouse/database/schema combination.
fn cache_path(c: &Connection) -> Option<std::path::PathBuf> {
    let key: String = ["account", "user", "role", "warehouse", "database", "schema"]
        .iter()
        .map(|k| c.get(*k).map_or("", String::as_str))
        .collect::<Vec<_>>()
        .join("_")
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    Some(config::cache_dir()?.join(format!("session-{key}.json")))
}

fn load_cache(c: &Connection) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(cache_path(c)?).ok()?).ok()?;
    (v["expires"].as_u64()? > now() + 60).then(|| v["token"].as_str().map(String::from))?
}

// Best effort: a cache failure must never break the run.
fn save_cache(c: &Connection, token: &str, expires: u64) {
    if let Some(path) = cache_path(c) {
        config::write_private(
            &path,
            json!({"token": token, "expires": expires})
                .to_string()
                .as_bytes(),
        );
    }
}

// Waits for the IdP redirect to localhost and extracts the `token` query parameter.
const BROWSER_LOGIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

async fn wait_for_token(listener: TcpListener) -> Result<String, String> {
    let (mut s, _) = tokio::time::timeout(BROWSER_LOGIN_TIMEOUT, listener.accept())
        .await
        .map_err(|_| "Timed out waiting for the browser login")?
        .map_err(|e| e.to_string())?;
    let mut buf = [0u8; 8192];
    let n = s.read(&mut buf).await.map_err(|e| e.to_string())?;
    let req = String::from_utf8_lossy(&buf[..n]);
    let _ = s
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\nLogin complete, you can close this tab.")
        .await;
    req.split("token=")
        .nth(1)
        .and_then(|t| t.split([' ', '&']).next())
        .map(String::from)
        .ok_or("No token in browser callback".into())
}

// Waits before the retries of a throttled request: 0.5s doubling up to 8s, about 15s in all.
const RETRY_FIRST: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(1)
} else {
    std::time::Duration::from_millis(500)
};
const RETRIES: u32 = 5;
// Result chunks downloaded at a time for one statement.
const CHUNKS_AT_ONCE: usize = 8;

// Sends the request, retrying while Snowflake throttles it (HTTP 429 or 503).
async fn post(mut req: reqwest::RequestBuilder) -> Result<(Value, u32), String> {
    let mut wait = RETRY_FIRST;
    for attempt in 0.. {
        let again = req.try_clone();
        let resp = req
            .send()
            .await
            .map_err(|e| format!("Cannot reach Snowflake: {e}"))?;
        let status = resp.status();
        match again {
            Some(next) if matches!(status.as_u16(), 429 | 503) && attempt < RETRIES => {
                tokio::time::sleep(wait).await;
                wait *= 2;
                req = next;
            }
            _ => {
                return resp.json().await.map(|v| (v, attempt)).map_err(|_| {
                    format!(
                        "Unexpected response from Snowflake (HTTP {status}); check the account identifier"
                    )
                });
            }
        }
    }
    unreachable!("the loop returns")
}

impl Session {
    #[cfg(test)]
    pub fn for_test(base: String) -> Self {
        Self {
            http: reqwest::Client::new(),
            base,
            token: "t".into(),
            running: Mutex::default(),
        }
    }

    /// Reuses a cached session token while it is valid, otherwise logs in with the configured authenticator.
    pub async fn connect(
        c: &Connection,
        log: &(dyn Fn(&str) + Send + Sync),
        can_prompt: bool,
    ) -> Result<Self, String> {
        let started = Instant::now();
        let session = Self::authenticate(c, log, can_prompt).await;
        let took = trace::secs(started.elapsed());
        trace::line(&format!("connect {took} ok={}", session.is_ok()));
        if session.is_ok() {
            log(&format!("Connected in {took}"));
        }
        session
    }

    async fn authenticate(
        c: &Connection,
        log: &(dyn Fn(&str) + Send + Sync),
        can_prompt: bool,
    ) -> Result<Self, String> {
        let auth = c
            .get("authenticator")
            .map_or(String::new(), |a| a.to_ascii_lowercase());
        let cacheable = auth == "externalbrowser" || auth == "username_password_mfa";
        if cacheable && let Some(token) = load_cache(c) {
            let s = Self {
                http: reqwest::Client::new(),
                base: endpoint(c)?.2,
                token,
                running: Mutex::default(),
            };
            if s.query("SELECT 1").await.is_ok() {
                return Ok(s);
            }
        }
        match auth.as_str() {
            "externalbrowser" => Self::login_browser(c, log).await,
            "username_password_mfa" => Self::login_mfa(c, can_prompt).await,
            _ => Self::login_key(c).await,
        }
    }

    async fn login_browser(
        c: &Connection,
        log: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<Self, String> {
        let (name, user, base) = endpoint(c)?;
        let http = reqwest::Client::new();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        let auth = post(
            http.post(format!(
                "{base}/session/authenticator-request?request_id={}",
                rid()
            ))
            .json(&json!({"data": {
                "ACCOUNT_NAME": name, "LOGIN_NAME": user,
                "AUTHENTICATOR": "EXTERNALBROWSER", "BROWSER_MODE_REDIRECT_PORT": port.to_string(),
                "CLIENT_APP_ID": APP.0, "CLIENT_APP_VERSION": APP.1,
            }})),
        )
        .await?
        .0;
        let data = check(&auth)?;
        let sso_url = data["ssoUrl"].as_str().ok_or("No ssoUrl in response")?;
        let proof = data["proofKey"].as_str().ok_or("No proofKey in response")?;

        log(&format!("Opening browser for SSO: {sso_url}"));
        let _ = Command::new("xdg-open").arg(sso_url).spawn();
        let token = wait_for_token(listener).await?;
        Self::finish(
            http,
            base,
            c,
            json!({"AUTHENTICATOR": "EXTERNALBROWSER", "TOKEN": token, "PROOF_KEY": proof}),
        )
        .await
    }

    /// Password login with a TOTP passcode from the config or the terminal.
    async fn login_mfa(c: &Connection, can_prompt: bool) -> Result<Self, String> {
        let password = c
            .get("password")
            .ok_or("Missing 'password' (set SNOWFLAKE_CONNECTIONS_<NAME>_PASSWORD)")?;
        let passcode = match c.get("passcode") {
            Some(p) => p.clone(),
            None if !can_prompt => {
                return Err(
                    "MFA passcode needed: set `passcode` in the connection or run `flurry sync` in a shell"
                        .into(),
                );
            }
            None => {
                eprint!("MFA passcode: ");
                let mut line = String::new();
                std::io::stdin()
                    .read_line(&mut line)
                    .map_err(|e| e.to_string())?;
                line.trim().to_string()
            }
        };
        Self::finish(
            reqwest::Client::new(),
            endpoint(c)?.2,
            c,
            json!({"AUTHENTICATOR": "USERNAME_PASSWORD_MFA", "PASSWORD": password, "PASSCODE": passcode, "EXT_AUTHN_DUO_METHOD": "passcode"}),
        )
        .await
    }

    async fn login_key(c: &Connection) -> Result<Self, String> {
        let (name, user, base) = endpoint(c)?;
        let path = c
            .get("private_key_file")
            .or_else(|| c.get("private_key_path"))
            .ok_or("Missing 'private_key_file' in connection")?;
        let pem = std::fs::read_to_string(config::expand(path)).map_err(|e| e.to_string())?;
        let id = format!(
            "{}.{}",
            name.to_ascii_uppercase(),
            user.to_ascii_uppercase()
        );
        let jwt = snowflake_jwt::generate_jwt_token(&pem, &id).map_err(|e| e.to_string())?;
        Self::finish(
            reqwest::Client::new(),
            base,
            c,
            json!({"AUTHENTICATOR": "SNOWFLAKE_JWT", "TOKEN": jwt}),
        )
        .await
    }

    async fn finish(
        http: reqwest::Client,
        base: String,
        c: &Connection,
        extra: Value,
    ) -> Result<Self, String> {
        let (name, user, _) = endpoint(c)?;
        let mut data = json!({
            "ACCOUNT_NAME": name, "LOGIN_NAME": user,
            "CLIENT_APP_ID": APP.0, "CLIENT_APP_VERSION": APP.1,
        });
        data.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let mut query = vec![("request_id", rid())];
        for (k, p) in [
            ("warehouse", "warehouse"),
            ("roleName", "role"),
            ("databaseName", "database"),
            ("schemaName", "schema"),
        ] {
            if let Some(v) = c.get(p) {
                query.push((k, v.to_string()));
            }
        }
        let login = post(
            http.post(format!("{base}/session/v1/login-request"))
                .query(&query)
                .json(&json!({ "data": data })),
        )
        .await?
        .0;
        let d = check(&login)?;
        let token = d["token"].as_str().ok_or("No session token")?.to_string();
        if c.get("authenticator").is_some() {
            save_cache(
                c,
                &token,
                now() + d["validityInSeconds"].as_u64().unwrap_or(3600),
            );
        }
        Ok(Self {
            http,
            base,
            token,
            running: Mutex::default(),
        })
    }

    /// Runs a read-only statement and returns all rows, following result chunks.
    pub async fn query(&self, sql: &str) -> Result<Rows, String> {
        guard(sql)?;
        let started = Instant::now();
        let mut stats = Stats::default();
        let result = self.execute(sql, &mut stats).await;
        let outcome = match &result {
            Ok(r) => format!("rows={}", r.rows.len()),
            Err(e) => format!("error=\"{e}\""),
        };
        trace::line(&format!(
            "query total={} server={} download={} {outcome} chunks={} polls={} retries={} id={} sql={sql}",
            trace::secs(started.elapsed()),
            trace::secs(stats.server),
            trace::secs(started.elapsed().saturating_sub(stats.server)),
            stats.chunks,
            stats.polls,
            stats.retries,
            stats.query_id,
        ));
        result
    }

    async fn execute(&self, sql: &str, stats: &mut Stats) -> Result<Rows, String> {
        let started = Instant::now();
        let id = rid();
        *self.running.lock().unwrap() = Some((id.clone(), sql.to_string()));
        let sent = post(
            self.http
                .post(format!(
                    "{}/queries/v1/query-request?requestId={id}",
                    self.base
                ))
                .header(
                    "Authorization",
                    format!("Snowflake Token=\"{}\"", self.token),
                )
                .json(&json!({"sqlText": sql, "asyncExec": false, "sequenceId": 1})),
        )
        .await;
        let v = match sent {
            Ok((v, retries)) => {
                stats.retries = retries;
                self.wait_result(v, stats).await
            }
            Err(e) => Err(e),
        };
        self.running.lock().unwrap().take();
        stats.server = started.elapsed();
        let v = v?;
        stats.query_id = v["data"]["queryId"].as_str().unwrap_or("-").to_string();
        let d = check(&v)?;
        let mut rows = rows_from(d);
        // Large results come in chunks, downloaded concurrently and appended in order.
        let chunks: Vec<_> = d["chunks"].as_array().into_iter().flatten().collect();
        stats.chunks = chunks.len();
        let downloads: Vec<_> = chunks.into_iter().map(|c| self.chunk(d, c)).collect();
        let mut pages = stream::iter(downloads).buffered(CHUNKS_AT_ONCE);
        while let Some(page) = pages.next().await {
            rows.rows.extend(page?);
        }
        Ok(rows)
    }

    /// Asks Snowflake to stop the statement in flight, if any; best effort.
    pub async fn abort(&self) {
        let Some((id, sql)) = self.running.lock().unwrap().take() else {
            return;
        };
        let url = format!("{}/queries/v1/abort-request?requestId={}", self.base, rid());
        let request = self
            .http
            .post(url)
            .header(
                "Authorization",
                format!("Snowflake Token=\"{}\"", self.token),
            )
            .json(&json!({"sqlText": sql, "requestId": id}));
        let _ = post(request).await;
    }

    // Snowflake answers a query running past ~45s with an in-progress code; its result is polled from `getResultUrl`.
    async fn wait_result(&self, mut v: Value, stats: &mut Stats) -> Result<Value, String> {
        while is_in_progress(&v) {
            let url = v["data"]["getResultUrl"]
                .as_str()
                .ok_or("Query in progress without getResultUrl")?;
            tokio::time::sleep(POLL_INTERVAL).await;
            let (next, retries) = post(self.http.get(format!("{}{url}", self.base)).header(
                "Authorization",
                format!("Snowflake Token=\"{}\"", self.token),
            ))
            .await?;
            v = next;
            stats.polls += 1;
            stats.retries += retries;
        }
        Ok(v)
    }

    async fn chunk(&self, d: &Value, chunk: &Value) -> Result<Vec<Vec<Option<String>>>, String> {
        let mut req = self
            .http
            .get(chunk["url"].as_str().ok_or("Chunk without url")?);
        if let Some(h) = d["chunkHeaders"].as_object() {
            for (k, v) in h {
                req = req.header(k, v.as_str().unwrap_or(""));
            }
        } else if let Some(key) = d["qrmk"].as_str() {
            req = req
                .header("x-amz-server-side-encryption-customer-algorithm", "AES256")
                .header("x-amz-server-side-encryption-customer-key", key);
        }
        let body = req
            .send()
            .await
            .map_err(|e| e.to_string())?
            .text()
            .await
            .map_err(|e| e.to_string())?;
        parse_chunk(&body)
    }
}

// Chunks are comma-separated JSON arrays without the outer brackets.
fn parse_chunk(body: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    let v: Value = serde_json::from_str(&format!("[{body}]")).map_err(|e| e.to_string())?;
    Ok(parse_rows(&v))
}

// Builds the first page of rows (inline `rowset`) with lowercased column names.
fn rows_from(d: &Value) -> Rows {
    let cols = d["rowtype"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|c| c["name"].as_str().unwrap_or("").to_ascii_lowercase())
                .collect()
        })
        .unwrap_or_default();
    Rows {
        cols,
        rows: parse_rows(&d["rowset"]),
    }
}

fn parse_rows(v: &Value) -> Vec<Vec<Option<String>>> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            r.as_array()
                .into_iter()
                .flatten()
                .map(|c| c.as_str().map(String::from))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_seconds_become_utc_timestamps() {
        assert_eq!(format_epoch("1700000000.123000000"), "2023-11-14 22:13:20");
        assert_eq!(
            format_epoch("1700000000.000000000 1440"),
            "2023-11-14 22:13:20"
        );
        assert_eq!(format_epoch("0"), "1970-01-01 00:00:00");
        assert_eq!(format_epoch("2023-11-14 22:13:20"), "2023-11-14 22:13:20");
        assert_eq!(format_epoch(""), "");
    }
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn guard_allows_only_show_and_select() {
        for ok in ["SHOW ROLES", "  select 1", "show\nusers"] {
            assert!(guard(ok).is_ok(), "{ok}");
        }
        for bad in [
            "GRANT ROLE a TO b",
            "drop table t",
            "",
            "ALTER USER u SET x=1",
            "USE ROLE r",
        ] {
            assert!(guard(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn check_returns_data_or_the_snowflake_message() {
        let ok = json!({"success": true, "data": {"a": 1}});
        assert_eq!(check(&ok).unwrap()["a"], 1);
        let err = json!({"success": false, "message": "Incorrect username or password"});
        assert_eq!(check(&err).unwrap_err(), "Incorrect username or password");
        assert!(check(&json!({"success": false})).is_err());
    }

    #[test]
    fn in_progress_codes_are_detected() {
        assert!(is_in_progress(&json!({"code": "333333", "success": true})));
        assert!(is_in_progress(&json!({"code": "333334", "success": true})));
        assert!(!is_in_progress(&json!({"code": null, "success": true})));
        assert!(!is_in_progress(&json!({"success": true})));
    }

    // Serves one canned HTTP/1.1 JSON body per connection and returns the requests it saw.
    fn mock(bodies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for body in bodies {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = s.read(&mut buf).unwrap();
                seen.push(
                    String::from_utf8_lossy(&buf[..n])
                        .lines()
                        .next()
                        .unwrap()
                        .into(),
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
            seen
        });
        (base, handle)
    }

    #[tokio::test]
    async fn query_polls_until_a_long_running_query_returns_its_rows() {
        let pending = json!({"code": "333333", "success": true,
            "data": {"getResultUrl": "/queries/q1/result"}});
        let done = json!({"success": true, "data": {
            "rowtype": [{"name": "ROLE"}], "rowset": [["A"], ["B"]]}});
        let (base, server) = mock(vec![
            pending.to_string(),
            pending.to_string(),
            done.to_string(),
        ]);
        let s = Session {
            http: reqwest::Client::new(),
            base,
            token: "t".into(),
            running: Mutex::default(),
        };
        let rows = s.query("SELECT 1").await.unwrap();
        assert_eq!(rows.rows.len(), 2);
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /queries/v1/query-request"));
        assert_eq!(seen[1], "GET /queries/q1/result HTTP/1.1");
        assert_eq!(seen[2], "GET /queries/q1/result HTTP/1.1");
    }

    // Like `mock`, but each answer is a full (status line, body) pair.
    fn mock_raw(answers: Vec<(&'static str, String)>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            for (status, body) in answers {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let _ = s.read(&mut buf).unwrap();
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                s.write_all(resp.as_bytes()).unwrap();
            }
        });
        (base, handle)
    }

    #[tokio::test]
    async fn throttled_requests_are_retried_until_they_pass() {
        let done = json!({"success": true, "data": {
            "rowtype": [{"name": "ROLE"}], "rowset": [["A"]]}});
        let (base, server) = mock_raw(vec![
            ("429 Too Many Requests", String::new()),
            ("503 Service Unavailable", "busy".into()),
            ("200 OK", done.to_string()),
        ]);
        let rows = Session::for_test(base).query("SHOW ROLES").await.unwrap();
        assert_eq!(rows.rows.len(), 1);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn throttling_that_lasts_fails_instead_of_retrying_forever() {
        let answers = (0..=RETRIES).map(|_| ("429 Too Many Requests", String::new()));
        let (base, server) = mock_raw(answers.collect());
        let err = Session::for_test(base).query("SHOW ROLES").await;
        assert!(err.is_err_and(|e| e.contains("HTTP 429")));
        server.join().unwrap();
    }

    #[tokio::test]
    async fn result_chunks_are_appended_in_order() {
        // The chunk server answers on its own port; the statement points at it.
        let (chunks, chunk_server) = mock_raw(vec![
            ("200 OK", r#"["B"],["C"]"#.into()),
            ("200 OK", r#"["D"]"#.into()),
        ]);
        let first = json!({"success": true, "data": {
            "rowtype": [{"name": "ROLE"}], "rowset": [["A"]],
            "chunks": [{"url": format!("{chunks}/1")}, {"url": format!("{chunks}/2")}]}});
        let (base, server) = mock_raw(vec![("200 OK", first.to_string())]);
        let rows = Session::for_test(base).query("SHOW ROLES").await.unwrap();
        let names: Vec<_> = rows.rows.iter().map(|r| r[0].clone().unwrap()).collect();
        assert_eq!(names, ["A", "B", "C", "D"]);
        server.join().unwrap();
        chunk_server.join().unwrap();
    }

    #[tokio::test]
    async fn abort_stops_only_the_statement_in_flight() {
        let (base, server) = mock(vec![json!({"success": true}).to_string()]);
        let s = Session {
            http: reqwest::Client::new(),
            base,
            token: "t".into(),
            running: Mutex::new(Some(("id".into(), "SELECT 1".into()))),
        };
        s.abort().await;
        s.abort().await;
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /queries/v1/abort-request?requestId="));
    }

    #[test]
    fn rows_keep_nulls_and_lowercase_column_names() {
        let d = json!({
            "rowtype": [{"name": "NAME"}, {"name": "COMMENT"}],
            "rowset": [["A", null], ["B", "hi"]],
        });
        let r = rows_from(&d);
        assert_eq!(r.cols, ["name", "comment"]);
        assert_eq!(r.get(0, "name").as_deref(), Some("A"));
        assert_eq!(r.get(0, "comment"), None);
        assert_eq!(r.get(1, "comment").as_deref(), Some("hi"));
        assert_eq!(r.get(1, "missing"), None);
    }

    #[test]
    fn chunk_bodies_without_outer_brackets_are_parsed() {
        let rows = parse_chunk(r#"["a","b"],["c",null]"#).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], [Some("c".to_string()), None]);
        assert!(parse_chunk("not json").is_err());
        assert!(parse_chunk("").unwrap().is_empty());
    }

    #[test]
    fn endpoint_lowercases_host_and_strips_region_from_name() {
        let c: Connection = [("account", "ORG-ACC.eu-west-1"), ("user", "u")]
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let (name, user, base) = endpoint(&c).unwrap();
        assert_eq!((name.as_str(), user.as_str()), ("ORG-ACC", "u"));
        assert_eq!(base, "https://org-acc.eu-west-1.snowflakecomputing.com");
        assert!(endpoint(&Connection::new()).is_err());
    }

    #[test]
    fn cache_path_differs_by_role_and_is_filesystem_safe() {
        let mk = |role: &str| -> Connection {
            [("account", "A.B"), ("user", "u@x.com"), ("role", role)]
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let a = cache_path(&mk("R1")).unwrap();
        assert_ne!(a, cache_path(&mk("R2")).unwrap());
        let file = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            file.starts_with("session-") && !file.contains(['@', '/']) && file.ends_with(".json")
        );
    }
}
