use crate::session::{Rows, Session};
use crate::store::Entity;
use crate::trace;
use futures_util::{StreamExt, TryStreamExt, stream};
use std::time::{Duration, Instant};

type Field = Option<String>;

#[derive(Clone)]
pub struct User {
    pub name: String,
    pub login_name: Field,
    pub default_role: Field,
    pub disabled: Field,
    pub created_on: Field,
}

#[derive(Clone)]
pub struct Role {
    pub name: String,
    pub owner: Field,
    pub created_on: Field,
    pub comment: Field,
    /// Number of users holding the role directly, as SHOW ROLES reports it; not stored.
    pub assigned_to_users: Field,
}

#[derive(Clone)]
pub struct Warehouse {
    pub name: String,
    pub owner: Field,
    pub kind: Field,
    pub size: Field,
    pub created_on: Field,
    pub comment: Field,
}

#[derive(Clone)]
pub struct UserRole {
    pub user: String,
    pub role: String,
    pub granted_by: Field,
    pub created_on: Field,
}

/// Parent role inherits the privileges of the child role.
#[derive(Clone)]
pub struct RoleEdge {
    pub parent: String,
    pub child: String,
    pub granted_by: Field,
    pub created_on: Field,
}

#[derive(Clone)]
pub struct WarehousePrivilege {
    pub role: String,
    pub warehouse: String,
    pub privilege: String,
    pub grant_option: Field,
    pub granted_by: Field,
}

/// Any privilege granted to a role; `name` is the fully qualified object name.
#[derive(Clone)]
pub struct Grant {
    pub role: String,
    pub privilege: String,
    pub granted_on: String,
    pub name: String,
    pub grant_option: Field,
    pub granted_by: Field,
}

/// Provenance of one collected dataset.
#[derive(Clone)]
pub struct Dataset {
    pub name: String,
    pub source: &'static str,
    pub latency_minutes: Option<u32>,
    pub rows: usize,
    pub collected_at: u64,
    /// Set when the dataset could not be collected; its rows are then unknown, not empty.
    pub error: Option<String>,
}

#[derive(Clone, Default)]
pub struct Snapshot {
    pub account: String,
    pub fingerprint: String,
    pub active_role: String,
    pub users: Vec<User>,
    pub roles: Vec<Role>,
    pub warehouses: Vec<Warehouse>,
    pub user_roles: Vec<UserRole>,
    pub role_edges: Vec<RoleEdge>,
    pub warehouse_privileges: Vec<WarehousePrivilege>,
    pub grants: Vec<Grant>,
    pub datasets: Vec<Dataset>,
}

const PAGE: usize = 10_000;
const USAGE_LATENCY: u32 = 120;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

type Log<'a> = &'a (dyn Fn(&str) + Sync);

// Shortens a statement to fit a log line: drops the SELECT column list and the WHERE clause.
fn short(sql: &str) -> String {
    let sql = sql.split(" WHERE ").next().unwrap_or(sql);
    match sql.split_once(" FROM ") {
        Some((_, table)) if sql.starts_with("SELECT") => format!("SELECT ... FROM {table}"),
        _ => sql.to_string(),
    }
}

// Runs a statement, logging it with its row count in one line since statements run concurrently.
async fn run(s: &Session, log: Log<'_>, sql: &str) -> Result<Rows, String> {
    let (r, took) = timed(s, sql).await?;
    log(&format!(
        "> {}: {} rows in {}",
        short(sql),
        r.rows.len(),
        trace::secs(took)
    ));
    Ok(r)
}

async fn timed(s: &Session, sql: &str) -> Result<(Rows, Duration), String> {
    let started = Instant::now();
    let rows = s.query(sql).await?;
    Ok((rows, started.elapsed()))
}

const SLOWEST: usize = 5;

// Logs to the sync window and to the timing log.
fn report(log: Log<'_>, line: &str) {
    log(line);
    trace::line(line);
}

// Sums up a concurrent batch: wall time against the time of each statement, then the slowest ones.
fn report_timings(log: Log<'_>, sql: &[String], took: &[Duration], wall: Duration) {
    let mut order: Vec<usize> = (0..took.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(took[i]));
    let Some(&median) = order.get(order.len() / 2) else {
        return;
    };
    report(
        log,
        &format!(
            "  {} statements in {} (sum {}, median {}, max {})",
            took.len(),
            trace::secs(wall),
            trace::secs(took.iter().sum()),
            trace::secs(took[median]),
            trace::secs(took[order[0]]),
        ),
    );
    for &i in order.iter().take(SLOWEST) {
        report(log, &format!("  slow {} {}", trace::secs(took[i]), sql[i]));
    }
}

// Pages through SHOW <object> with LIMIT/FROM until a short page is returned.
async fn show_paged(s: &Session, log: Log<'_>, object: &str) -> Result<Rows, String> {
    let mut all: Option<Rows> = None;
    let mut from = String::new();
    loop {
        let page = run(s, log, &format!("SHOW {object} LIMIT {PAGE}{from}")).await?;
        let n = page.rows.len();
        let last = page.get(n.wrapping_sub(1), "name");
        match &mut all {
            Some(a) => a.rows.extend(page.rows),
            None => all = Some(page),
        }
        match last {
            Some(name) if n == PAGE => from = format!(" FROM '{}'", name.replace('\'', "''")),
            _ => return Ok(all.expect("set above")),
        }
    }
}

fn dataset(name: &str, source: &'static str, latency: Option<u32>, rows: usize) -> Dataset {
    Dataset {
        name: name.into(),
        source,
        latency_minutes: latency,
        rows,
        collected_at: now(),
        error: None,
    }
}

fn failed(name: &str, source: &'static str, latency: Option<u32>, error: &str) -> Dataset {
    Dataset {
        error: Some(error.into()),
        ..dataset(name, source, latency, 0)
    }
}

pub const IDENTITY_SQL: &str = "SELECT CURRENT_ACCOUNT() AS ACCOUNT, CURRENT_ROLE() AS ROLE, CURRENT_ORGANIZATION_NAME() AS ORG, CURRENT_ACCOUNT_NAME() AS ACCOUNT_NAME, CURRENT_REGION() AS REGION";

/// Stable account identity (`ORG-ACCOUNT (REGION)`), falling back to the account locator.
pub fn fingerprint(id: &Rows) -> String {
    let get = |c| id.get(0, c).filter(|v| !v.is_empty());
    let name = match (get("org"), get("account_name")) {
        (Some(o), Some(a)) => format!("{o}-{a}"),
        _ => get("account").unwrap_or_default(),
    };
    match get("region") {
        Some(r) => format!("{name} ({r})"),
        None => name,
    }
}

/// Refuses to merge data from another account into a snapshot; legacy snapshots without a fingerprint are accepted.
pub fn ensure_same_account(stored: &str, current: &str) -> Result<(), String> {
    if stored.is_empty() || stored == current {
        return Ok(());
    }
    Err(format!(
        "The latest snapshot is from account {stored} but this login is {current}. Run `flurry sync` to take a new snapshot."
    ))
}

/// Quotes a Snowflake identifier so raw input can never alter the statement.
pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

// Keeps the rows for which `keep` holds.
fn keep(r: Rows, keep: impl Fn(&Rows, usize) -> bool) -> Rows {
    let idx: Vec<usize> = (0..r.rows.len()).filter(|&i| keep(&r, i)).collect();
    let rows = idx.iter().map(|&i| r.rows[i].clone()).collect();
    Rows { cols: r.cols, rows }
}

/// Error suffix for an entity that no longer exists or is hidden from the active role.
pub const NOT_FOUND: &str = "not found or not visible to the active role";

// SHOW ... LIKE is a case-insensitive pattern, so the exact name is matched afterwards.
async fn show_exact(s: &Session, object: &str, name: &str) -> Result<Rows, String> {
    let pattern = name.replace('\\', "\\\\").replace('\'', "''");
    let r = s.query(&format!("SHOW {object} LIKE '{pattern}'")).await?;
    let r = keep(r, |r, i| r.get(i, "name").as_deref() == Some(name));
    if r.rows.is_empty() {
        return Err(format!("{name}: {NOT_FOUND}"));
    }
    Ok(r)
}

/// Re-reads one entity and its grants with targeted SHOW commands; the result holds only the affected rows.
pub async fn refresh(s: &Session, entity: Entity, name: &str) -> Result<Snapshot, String> {
    let mut snap = Snapshot::default();
    let q = quote_ident(name);
    match entity {
        Entity::Users => {
            let r = show_exact(s, "USERS", name).await?;
            snap.users.push(user_at(&r, 0));
            let g = s.query(&format!("SHOW GRANTS TO USER {q}")).await?;
            snap.user_roles = user_grants(name, &g);
            snap.datasets.push(dataset(
                &format!("refresh users {name}"),
                "SHOW GRANTS TO USER",
                None,
                snap.user_roles.len(),
            ));
        }
        Entity::Roles => {
            let r = show_exact(s, "ROLES", name).await?;
            snap.roles.push(role_at(&r, 0));
            let to = s.query(&format!("SHOW GRANTS TO ROLE {q}")).await?;
            (snap.role_edges, snap.warehouse_privileges) = split_role_grants(&to);
            snap.grants = role_grants(&to);
            let of = s.query(&format!("SHOW GRANTS OF ROLE {q}")).await?;
            let (users, parents) = role_holders(name, &of);
            snap.user_roles = users;
            snap.role_edges.extend(parents);
            let rows = snap.user_roles.len() + snap.role_edges.len() + snap.grants.len();
            snap.datasets.push(dataset(
                &format!("refresh roles {name}"),
                "SHOW GRANTS TO/OF ROLE",
                None,
                rows,
            ));
        }
        Entity::Warehouses => {
            let r = show_exact(s, "WAREHOUSES", name).await?;
            snap.warehouses.push(warehouse_at(&r, 0));
            let g = s.query(&format!("SHOW GRANTS ON WAREHOUSE {q}")).await?;
            let g = keep(g, |r, i| {
                r.get(i, "granted_to").as_deref() == Some("ROLE")
                    && r.get(i, "granted_on").as_deref() == Some("WAREHOUSE")
            });
            (_, snap.warehouse_privileges) = split_role_grants(&g);
            snap.datasets.push(dataset(
                &format!("refresh warehouses {name}"),
                "SHOW GRANTS ON WAREHOUSE",
                None,
                snap.warehouse_privileges.len(),
            ));
        }
    }
    Ok(snap)
}

// SHOW GRANTS TO USER lists the roles in the `role` column.
fn user_grants(user: &str, r: &Rows) -> Vec<UserRole> {
    (0..r.rows.len())
        .map(|i| UserRole {
            user: user.into(),
            role: r.get(i, "role").unwrap_or_default(),
            granted_by: r.get(i, "granted_by"),
            created_on: r.time(i, "created_on"),
        })
        .collect()
}

// SHOW GRANTS OF ROLE lists who holds the role: users and parent roles that inherit it.
fn role_holders(role: &str, r: &Rows) -> (Vec<UserRole>, Vec<RoleEdge>) {
    let (mut users, mut parents) = (Vec::new(), Vec::new());
    for i in 0..r.rows.len() {
        let grantee = r.get(i, "grantee_name").unwrap_or_default();
        let (granted_by, created_on) = (r.get(i, "granted_by"), r.time(i, "created_on"));
        match r.get(i, "granted_to").as_deref() {
            Some("USER") => users.push(UserRole {
                user: grantee,
                role: role.into(),
                granted_by,
                created_on,
            }),
            Some("ROLE") => parents.push(RoleEdge {
                parent: grantee,
                child: role.into(),
                granted_by,
                created_on,
            }),
            _ => {}
        }
    }
    (users, parents)
}

fn user_at(r: &Rows, i: usize) -> User {
    User {
        name: r.get(i, "name").unwrap_or_default(),
        login_name: r.get(i, "login_name"),
        default_role: r.get(i, "default_role"),
        disabled: r.get(i, "disabled"),
        created_on: r.time(i, "created_on"),
    }
}

fn role_at(r: &Rows, i: usize) -> Role {
    Role {
        name: r.get(i, "name").unwrap_or_default(),
        owner: r.get(i, "owner"),
        created_on: r.time(i, "created_on"),
        comment: r.get(i, "comment"),
        assigned_to_users: r.get(i, "assigned_to_users"),
    }
}

fn warehouse_at(r: &Rows, i: usize) -> Warehouse {
    Warehouse {
        name: r.get(i, "name").unwrap_or_default(),
        owner: r.get(i, "owner"),
        kind: r.get(i, "type"),
        size: r.get(i, "size"),
        created_on: r.time(i, "created_on"),
        comment: r.get(i, "comment"),
    }
}

/// Ok with the message when access was denied, so the dataset is recorded as failed; Err for any other error, which aborts.
fn access_denied(e: String, hint: &str) -> Result<String, String> {
    let lower = e.to_lowercase();
    let msg = format!("{e} ({hint})");
    if lower.contains("does not exist or not authorized")
        || lower.contains("insufficient privileges")
    {
        Ok(msg)
    } else {
        Err(msg)
    }
}

/// Splits GRANTS_TO_ROLES rows into role inheritance edges and warehouse privileges, ignoring other grants.
fn split_role_grants(r: &Rows) -> (Vec<RoleEdge>, Vec<WarehousePrivilege>) {
    let (mut edges, mut privileges) = (Vec::new(), Vec::new());
    for i in 0..r.rows.len() {
        let name = r.get(i, "name").unwrap_or_default();
        let grantee = r.get(i, "grantee_name").unwrap_or_default();
        let on = r.get(i, "granted_on");
        if on.as_deref() == Some("ROLE") && r.get(i, "privilege").as_deref() == Some("USAGE") {
            // GRANT ROLE <name> TO ROLE <grantee>: the grantee (parent) inherits the named (child) role.
            edges.push(RoleEdge {
                parent: grantee,
                child: name,
                granted_by: r.get(i, "granted_by"),
                created_on: r.time(i, "created_on"),
            });
        } else if on.as_deref() == Some("WAREHOUSE") {
            privileges.push(WarehousePrivilege {
                role: grantee,
                warehouse: name,
                privilege: r.get(i, "privilege").unwrap_or_default(),
                grant_option: r.get(i, "grant_option"),
                granted_by: r.get(i, "granted_by"),
            });
        }
    }
    (edges, privileges)
}

// ACCOUNT_USAGE splits the qualified name into TABLE_CATALOG and TABLE_SCHEMA; SHOW GRANTS already qualifies NAME.
fn role_grants(r: &Rows) -> Vec<Grant> {
    (0..r.rows.len())
        .map(|i| {
            let on = r.get(i, "granted_on").unwrap_or_default();
            let name = r.get(i, "name").unwrap_or_default();
            let scope = match on.as_str() {
                "DATABASE" => vec![],
                "SCHEMA" => vec![r.get(i, "table_catalog")],
                _ => vec![r.get(i, "table_catalog"), r.get(i, "table_schema")],
            };
            let mut parts: Vec<String> = scope
                .into_iter()
                .flatten()
                .filter(|p| !p.is_empty())
                .collect();
            parts.push(name);
            Grant {
                role: r.get(i, "grantee_name").unwrap_or_default(),
                privilege: r.get(i, "privilege").unwrap_or_default(),
                granted_on: on,
                name: parts.join("."),
                grant_option: r.get(i, "grant_option"),
                granted_by: r.get(i, "granted_by"),
            }
        })
        .collect()
}

/// Number of "Collecting ..." steps `collect` logs, for the TUI progress bar.
pub const STEPS: usize = 2;

// Above this many roles one bulk ACCOUNT_USAGE read beats the SHOW GRANTS per role.
const FANOUT_MAX_ROLES: usize = 4000;
const CONCURRENCY: usize = 64;

const GRANT_DATASETS: [&str; 3] = ["role_edges", "warehouse_privileges", "role_grants"];

/// Collects a full metadata snapshot; access denied on a grant dataset records it as failed, any other error aborts.
/// `listed` receives the users, roles and warehouses as soon as they are known, before the slower grants.
pub async fn collect(
    s: &Session,
    log: Log<'_>,
    listed: &(dyn Fn(&Snapshot) + Sync),
) -> Result<Snapshot, String> {
    let started = Instant::now();
    let mut snap = Snapshot::default();

    log("Collecting users, roles and warehouses...");
    let (id, users, roles, warehouses) = tokio::try_join!(
        run(s, log, IDENTITY_SQL),
        show_paged(s, log, "USERS"),
        show_paged(s, log, "ROLES"),
        run(s, log, "SHOW WAREHOUSES"),
    )?;
    snap.account = id.get(0, "account").unwrap_or_default();
    snap.active_role = id.get(0, "role").unwrap_or_default();
    snap.fingerprint = fingerprint(&id);
    snap.users = (0..users.rows.len()).map(|i| user_at(&users, i)).collect();
    snap.roles = (0..roles.rows.len()).map(|i| role_at(&roles, i)).collect();
    snap.warehouses = (0..warehouses.rows.len())
        .map(|i| warehouse_at(&warehouses, i))
        .collect();
    for (name, source, rows) in [
        ("users", "SHOW USERS", snap.users.len()),
        ("roles", "SHOW ROLES", snap.roles.len()),
        ("warehouses", "SHOW WAREHOUSES", snap.warehouses.len()),
    ] {
        snap.datasets.push(dataset(name, source, None, rows));
    }
    report(
        log,
        &format!("Lists collected in {}", trace::secs(started.elapsed())),
    );
    listed(&snap);

    if snap.roles.len() <= FANOUT_MAX_ROLES {
        log("Collecting grants...");
        show_grants(s, log, &mut snap).await?;
    } else {
        log("Collecting grants from ACCOUNT_USAGE (can take a few minutes)...");
        usage_grants(s, log, &mut snap).await?;
    }
    report(
        log,
        &format!("Collected in {}", trace::secs(started.elapsed())),
    );
    Ok(snap)
}

// Current grants from SHOW GRANTS per role, run concurrently; they need no warehouse.
// OF ROLE only lists the users here, so it is skipped for a role SHOW ROLES reports as assigned to no user.
async fn show_grants(s: &Session, log: Log<'_>, snap: &mut Snapshot) -> Result<(), String> {
    // (role index, whether the statement is OF ROLE) for each statement.
    let mut plan = Vec::new();
    let mut sql = Vec::new();
    for (i, r) in snap.roles.iter().enumerate() {
        let q = quote_ident(&r.name);
        plan.push((i, false));
        sql.push(format!("SHOW GRANTS TO ROLE {q}"));
        if r.assigned_to_users.as_deref() != Some("0") {
            plan.push((i, true));
            sql.push(format!("SHOW GRANTS OF ROLE {q}"));
        }
    }
    log(&format!(
        "> SHOW GRANTS TO ROLE / OF ROLE: {} statements for {} roles",
        sql.len(),
        snap.roles.len()
    ));
    // Collected first: a lazy closure here makes the sync future fail the `Send` check of `tokio::spawn`.
    let queries: Vec<_> = sql.iter().map(|q| timed(s, q)).collect();
    let started = Instant::now();
    let results: Result<Vec<(Rows, Duration)>, String> = stream::iter(queries)
        .buffered(CONCURRENCY)
        .try_collect()
        .await;
    let (to, of) = ("SHOW GRANTS TO ROLE", "SHOW GRANTS OF ROLE");
    match results {
        Ok(results) => {
            let (results, took): (Vec<Rows>, Vec<Duration>) = results.into_iter().unzip();
            report_timings(log, &sql, &took, started.elapsed());
            log(&format!(
                "  {} rows",
                results.iter().map(|r| r.rows.len()).sum::<usize>()
            ));
            for ((role, of_role), rows) in plan.into_iter().zip(&results) {
                if of_role {
                    let holders = role_holders(&snap.roles[role].name, rows).0;
                    snap.user_roles.extend(holders);
                } else {
                    let (edges, privileges) = split_role_grants(rows);
                    snap.role_edges.extend(edges);
                    snap.warehouse_privileges.extend(privileges);
                    snap.grants.extend(role_grants(rows));
                }
            }
            let rows = [
                snap.role_edges.len(),
                snap.warehouse_privileges.len(),
                snap.grants.len(),
            ];
            snap.datasets
                .push(dataset("user_roles", of, None, snap.user_roles.len()));
            for (name, rows) in GRANT_DATASETS.iter().zip(rows) {
                snap.datasets.push(dataset(name, to, None, rows));
            }
        }
        Err(e) => {
            let msg = access_denied(e, "a role may have been dropped during the sync")?;
            snap.datasets.push(failed("user_roles", of, None, &msg));
            for name in GRANT_DATASETS {
                snap.datasets.push(failed(name, to, None, &msg));
            }
        }
    }
    Ok(())
}

const USAGE_HINT: &str = "the active role needs access to SNOWFLAKE.ACCOUNT_USAGE";

// Bulk grants from ACCOUNT_USAGE: one slow read each, up to USAGE_LATENCY minutes old.
async fn usage_grants(s: &Session, log: Log<'_>, snap: &mut Snapshot) -> Result<(), String> {
    let (users, roles) = tokio::join!(
        run(
            s,
            log,
            "SELECT TO_VARCHAR(CREATED_ON) AS CREATED_ON, ROLE, GRANTEE_NAME, GRANTED_BY FROM SNOWFLAKE.ACCOUNT_USAGE.GRANTS_TO_USERS WHERE DELETED_ON IS NULL"
        ),
        run(
            s,
            log,
            "SELECT TO_VARCHAR(CREATED_ON) AS CREATED_ON, PRIVILEGE, GRANTED_ON, TABLE_CATALOG, TABLE_SCHEMA, NAME, GRANTEE_NAME, GRANT_OPTION, GRANTED_BY FROM SNOWFLAKE.ACCOUNT_USAGE.GRANTS_TO_ROLES WHERE DELETED_ON IS NULL AND GRANTED_TO = 'ROLE'"
        ),
    );
    let src = "ACCOUNT_USAGE.GRANTS_TO_USERS";
    match users {
        Ok(r) => {
            for i in 0..r.rows.len() {
                snap.user_roles.push(UserRole {
                    user: r.get(i, "grantee_name").unwrap_or_default(),
                    role: r.get(i, "role").unwrap_or_default(),
                    granted_by: r.get(i, "granted_by"),
                    created_on: r.time(i, "created_on"),
                });
            }
            snap.datasets.push(dataset(
                "user_roles",
                src,
                Some(USAGE_LATENCY),
                snap.user_roles.len(),
            ));
        }
        Err(e) => snap.datasets.push(failed(
            "user_roles",
            src,
            Some(USAGE_LATENCY),
            &access_denied(e, USAGE_HINT)?,
        )),
    }

    let src = "ACCOUNT_USAGE.GRANTS_TO_ROLES";
    match roles {
        Ok(r) => {
            (snap.role_edges, snap.warehouse_privileges) = split_role_grants(&r);
            snap.grants = role_grants(&r);
            let rows = [
                snap.role_edges.len(),
                snap.warehouse_privileges.len(),
                snap.grants.len(),
            ];
            for (name, rows) in GRANT_DATASETS.iter().zip(rows) {
                snap.datasets
                    .push(dataset(name, src, Some(USAGE_LATENCY), rows));
            }
        }
        Err(e) => {
            let msg = access_denied(e, USAGE_HINT)?;
            for name in GRANT_DATASETS {
                snap.datasets
                    .push(failed(name, src, Some(USAGE_LATENCY), &msg));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_access_denied_is_recorded_as_failed() {
        assert!(
            access_denied(
                "SQL compilation error: Object 'X' does not exist or not authorized.".into(),
                USAGE_HINT
            )
            .is_ok()
        );
        assert!(
            access_denied(
                "SQL access control error: Insufficient privileges to operate on schema".into(),
                USAGE_HINT
            )
            .is_ok()
        );
        assert!(access_denied("Cannot reach Snowflake: timeout".into(), USAGE_HINT).is_err());
    }

    type Answer = Result<(Vec<&'static str>, Vec<Vec<&'static str>>), &'static str>;

    // Answers every statement from `answer(sql)` as (columns, rows), or fails it with the given message.
    fn mock(answer: fn(&str) -> Answer) -> Session {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                std::thread::spawn(move || {
                    let mut s = stream.unwrap();
                    let (mut req, mut buf) = (Vec::new(), [0u8; 4096]);
                    let body = loop {
                        let n = s.read(&mut buf).unwrap();
                        req.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&req);
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let len: usize = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length: ")?
                                        .parse()
                                        .ok()
                                })
                                .unwrap();
                            if body.len() >= len {
                                break body.to_string();
                            }
                        }
                    };
                    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
                    let out = match answer(v["sqlText"].as_str().unwrap()) {
                        Ok((cols, rows)) => serde_json::json!({"success": true, "data": {
                            "rowtype": cols.iter().map(|c| serde_json::json!({"name": c})).collect::<Vec<_>>(),
                            "rowset": rows,
                        }}),
                        Err(message) => serde_json::json!({"success": false, "message": message}),
                    }
                    .to_string();
                    let _ = s.write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}", out.len()).as_bytes(),
                    );
                });
            }
        });
        Session::for_test(base)
    }

    fn account(sql: &str) -> Answer {
        Ok(match sql {
            IDENTITY_SQL => (vec!["ACCOUNT", "ROLE"], vec![vec!["AB123", "AUDITOR"]]),
            s if s.starts_with("SHOW USERS") => (vec!["name"], vec![vec!["JANE"]]),
            s if s.starts_with("SHOW ROLES") => {
                (vec!["name"], vec![vec!["ANALYST"], vec!["READER"]])
            }
            "SHOW WAREHOUSES" => (vec!["name"], vec![vec!["WH_A"]]),
            "SHOW GRANTS TO ROLE \"ANALYST\"" => (
                vec!["privilege", "granted_on", "name", "grantee_name"],
                vec![vec!["USAGE", "ROLE", "READER", "ANALYST"]],
            ),
            "SHOW GRANTS TO ROLE \"READER\"" => (
                vec!["privilege", "granted_on", "name", "grantee_name"],
                vec![
                    vec!["USAGE", "WAREHOUSE", "WH_A", "READER"],
                    vec!["SELECT", "TABLE", "DB.S.T", "READER"],
                ],
            ),
            "SHOW GRANTS OF ROLE \"ANALYST\"" => (
                vec!["role", "granted_to", "grantee_name"],
                vec![vec!["ANALYST", "USER", "JANE"]],
            ),
            "SHOW GRANTS OF ROLE \"READER\"" => (
                vec!["role", "granted_to", "grantee_name"],
                vec![vec!["READER", "ROLE", "ANALYST"]],
            ),
            _ => return Err("unexpected statement"),
        })
    }

    #[tokio::test]
    async fn sync_collects_grants_from_show_commands_only() {
        let snap = collect(&mock(account), &|_| {}, &|_| {}).await.unwrap();
        assert_eq!(
            (snap.account.as_str(), snap.active_role.as_str()),
            ("AB123", "AUDITOR")
        );
        assert_eq!(
            (snap.users.len(), snap.roles.len(), snap.warehouses.len()),
            (1, 2, 1)
        );
        assert_eq!(snap.user_roles.len(), 1);
        assert_eq!(
            (
                snap.user_roles[0].user.as_str(),
                snap.user_roles[0].role.as_str()
            ),
            ("JANE", "ANALYST")
        );
        assert_eq!(snap.role_edges.len(), 1);
        assert_eq!(
            (
                snap.role_edges[0].parent.as_str(),
                snap.role_edges[0].child.as_str()
            ),
            ("ANALYST", "READER")
        );
        assert_eq!(snap.warehouse_privileges.len(), 1);
        assert_eq!(snap.grants.len(), 3);
        assert_eq!(snap.datasets.len(), 7);
        assert!(
            snap.datasets
                .iter()
                .all(|d| d.error.is_none() && d.latency_minutes.is_none())
        );
    }

    #[tokio::test]
    async fn roles_assigned_to_no_user_skip_show_grants_of_role() {
        fn counted(sql: &str) -> Answer {
            match sql {
                s if s.starts_with("SHOW ROLES") => Ok((
                    vec!["name", "assigned_to_users"],
                    vec![vec!["ANALYST", "1"], vec!["READER", "0"]],
                )),
                "SHOW GRANTS OF ROLE \"READER\"" => Err("must not be asked"),
                _ => account(sql),
            }
        }
        let listed = std::sync::Mutex::new(Vec::new());
        let snap = collect(&mock(counted), &|_| {}, &|s| {
            listed
                .lock()
                .unwrap()
                .push((s.roles.len(), s.grants.len(), s.datasets.len()))
        })
        .await
        .unwrap();
        // The lists are handed over once, before any grant is collected.
        assert_eq!(*listed.lock().unwrap(), [(2, 0, 3)]);
        assert_eq!(snap.user_roles.len(), 1);
        assert_eq!(snap.role_edges.len(), 1);
        assert_eq!(snap.grants.len(), 3);
        assert!(snap.datasets.iter().all(|d| d.error.is_none()));
    }

    #[tokio::test]
    async fn denied_show_grants_marks_the_grant_datasets_failed() {
        fn denied(sql: &str) -> Answer {
            if sql.starts_with("SHOW GRANTS OF") {
                return Err("Role 'READER' does not exist or not authorized.");
            }
            account(sql)
        }
        let snap = collect(&mock(denied), &|_| {}, &|_| {}).await.unwrap();
        let failed: Vec<&str> = snap
            .datasets
            .iter()
            .filter(|d| d.error.is_some())
            .map(|d| d.name.as_str())
            .collect();
        assert_eq!(
            failed,
            [
                "user_roles",
                "role_edges",
                "warehouse_privileges",
                "role_grants"
            ]
        );
        assert_eq!(snap.roles.len(), 2);
    }

    #[tokio::test]
    async fn other_errors_abort_the_sync() {
        fn broken(sql: &str) -> Answer {
            if sql.starts_with("SHOW GRANTS") {
                return Err("Internal error");
            }
            account(sql)
        }
        assert!(collect(&mock(broken), &|_| {}, &|_| {}).await.is_err());
    }

    fn rows<const N: usize>(cols: [&str; N], data: &[[&str; N]]) -> Rows {
        Rows {
            cols: cols.iter().map(|c| c.to_string()).collect(),
            rows: data
                .iter()
                .map(|r| r.iter().map(|c| Some(c.to_string())).collect())
                .collect(),
        }
    }

    #[test]
    fn child_role_grant_becomes_parent_inherits_child_edge() {
        let r = rows(
            [
                "privilege",
                "granted_on",
                "name",
                "grantee_name",
                "grant_option",
                "granted_by",
                "created_on",
            ],
            &[[
                "USAGE",
                "ROLE",
                "DATA_READ_ONLY",
                "ANALYST",
                "false",
                "SECURITYADMIN",
                "t1",
            ]],
        );
        let (edges, privileges) = split_role_grants(&r);
        assert!(privileges.is_empty());
        assert_eq!(
            (edges[0].parent.as_str(), edges[0].child.as_str()),
            ("ANALYST", "DATA_READ_ONLY")
        );
        assert_eq!(edges[0].granted_by.as_deref(), Some("SECURITYADMIN"));
    }

    #[test]
    fn warehouse_grant_becomes_privilege_of_the_grantee_role() {
        let r = rows(
            [
                "privilege",
                "granted_on",
                "name",
                "grantee_name",
                "grant_option",
                "granted_by",
                "created_on",
            ],
            &[[
                "MONITOR",
                "WAREHOUSE",
                "WH_A",
                "DATA_READ_ONLY",
                "true",
                "SYSADMIN",
                "t2",
            ]],
        );
        let (edges, privileges) = split_role_grants(&r);
        assert!(edges.is_empty());
        let p = &privileges[0];
        assert_eq!(
            (p.role.as_str(), p.warehouse.as_str(), p.privilege.as_str()),
            ("DATA_READ_ONLY", "WH_A", "MONITOR")
        );
        assert_eq!(p.grant_option.as_deref(), Some("true"));
    }

    #[test]
    fn mixed_rows_are_split_in_order() {
        let r = rows(
            ["privilege", "granted_on", "name", "grantee_name"],
            &[
                ["USAGE", "ROLE", "C1", "P1"],
                ["USAGE", "WAREHOUSE", "W1", "P1"],
                ["USAGE", "ROLE", "C2", "P1"],
            ],
        );
        let (edges, privileges) = split_role_grants(&r);
        assert_eq!(
            edges.iter().map(|e| e.child.as_str()).collect::<Vec<_>>(),
            ["C1", "C2"]
        );
        assert_eq!(privileges.len(), 1);
    }

    #[test]
    fn fingerprint_prefers_org_account_name_and_region() {
        let r = rows(
            ["account", "org", "account_name", "region"],
            &[["AB123", "ACME", "PROD", "AWS_US_EAST_1"]],
        );
        assert_eq!(fingerprint(&r), "ACME-PROD (AWS_US_EAST_1)");
        let r = rows(["account"], &[["AB123"]]);
        assert_eq!(fingerprint(&r), "AB123");
    }

    #[test]
    fn logged_statements_drop_the_column_list_and_filters() {
        assert_eq!(short("SHOW USERS LIMIT 10"), "SHOW USERS LIMIT 10");
        assert_eq!(
            short("SELECT A, B FROM SNOWFLAKE.ACCOUNT_USAGE.X WHERE DELETED_ON IS NULL"),
            "SELECT ... FROM SNOWFLAKE.ACCOUNT_USAGE.X"
        );
    }

    #[test]
    fn refresh_refuses_a_different_account() {
        assert!(ensure_same_account("ACME-PROD (R1)", "ACME-PROD (R1)").is_ok());
        assert!(ensure_same_account("", "ACME-PROD (R1)").is_ok());
        let err = ensure_same_account("ACME-PROD (R1)", "OTHER-DEV (R1)").unwrap_err();
        assert!(err.contains("ACME-PROD (R1)") && err.contains("OTHER-DEV (R1)"));
    }

    #[test]
    fn identifiers_are_quoted_and_escaped() {
        assert_eq!(quote_ident("ANALYST"), "\"ANALYST\"");
        assert_eq!(quote_ident("A\"; DROP"), "\"A\"\"; DROP\"");
    }

    #[test]
    fn role_holders_split_users_and_parent_roles() {
        let r = rows(
            ["granted_to", "grantee_name"],
            &[
                ["USER", "JANE"],
                ["ROLE", "SYSADMIN"],
                ["DATABASE_ROLE", "X"],
            ],
        );
        let (users, parents) = role_holders("ANALYST", &r);
        assert_eq!(users[0].user, "JANE");
        assert_eq!(users[0].role, "ANALYST");
        assert_eq!(parents.len(), 1);
        assert_eq!(
            (parents[0].parent.as_str(), parents[0].child.as_str()),
            ("SYSADMIN", "ANALYST")
        );
    }

    #[test]
    fn role_grants_keep_only_role_usage_and_warehouse_rows() {
        let r = rows(
            ["privilege", "granted_on", "name", "grantee_name"],
            &[
                ["USAGE", "ROLE", "C1", "P1"],
                ["OWNERSHIP", "ROLE", "C2", "P1"],
                ["SELECT", "TABLE", "T1", "P1"],
                ["USAGE", "WAREHOUSE", "W1", "P1"],
            ],
        );
        let (edges, privileges) = split_role_grants(&r);
        assert_eq!(edges.len(), 1);
        assert_eq!(privileges.len(), 1);
        assert_eq!(role_grants(&r).len(), 4);
    }

    #[test]
    fn grant_names_are_qualified_from_account_usage_columns() {
        let r = rows(
            [
                "privilege",
                "granted_on",
                "table_catalog",
                "table_schema",
                "name",
                "grantee_name",
            ],
            &[
                ["USAGE", "DATABASE", "DB", "", "DB", "R"],
                ["USAGE", "SCHEMA", "DB", "S", "S", "R"],
                ["SELECT", "TABLE", "DB", "S", "T", "R"],
                ["USAGE", "WAREHOUSE", "", "", "WH", "R"],
            ],
        );
        let names: Vec<String> = role_grants(&r).into_iter().map(|g| g.name).collect();
        assert_eq!(names, ["DB", "DB.S", "DB.S.T", "WH"]);
    }
}
