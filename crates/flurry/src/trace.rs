//! Timing log of syncs, appended to `sync.log` in the data directory.

use crate::config;
use crate::session::format_epoch;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static FILE: OnceLock<Option<File>> = OnceLock::new();

pub fn path() -> Option<PathBuf> {
    Some(config::data_dir()?.join("sync.log"))
}

/// Opens the log file; until then `line` does nothing, and a failure keeps it that way.
pub fn enable() {
    FILE.get_or_init(|| {
        let path = path()?;
        std::fs::create_dir_all(path.parent()?).ok()?;
        OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
            .ok()
    });
}

/// The lines of the last sync in the timing log, shortened for the TUI.
pub fn last_run() -> Vec<String> {
    let text = path().and_then(|p| std::fs::read_to_string(p).ok());
    view(&text.unwrap_or_default())
}

// Splits a logged line into its time of day, process id and message.
fn parts(line: &str) -> Option<(&str, &str, &str)> {
    let (_date, rest) = line.split_once(' ')?;
    let (time, rest) = rest.split_once("Z pid=")?;
    let (pid, msg) = rest.split_once(' ')?;
    Some((time, pid, msg))
}

// A statement keeps only what fits the window: duration, rows or error, retries and SQL.
fn compact(msg: &str) -> String {
    let Some((head, sql)) = msg
        .strip_prefix("query ")
        .and_then(|m| m.split_once(" sql="))
    else {
        return msg.to_string();
    };
    let field = |name: &str| head.split(' ').find_map(|f| f.strip_prefix(name));
    let outcome = match head.split_once(" error=\"") {
        Some((_, e)) => format!("error: {}", e.split("\" chunks=").next().unwrap_or(e)),
        None => format!("rows={}", field("rows=").unwrap_or("?")),
    };
    let retries = match field("retries=") {
        Some("0") | None => String::new(),
        Some(n) => format!(" retries={n}"),
    };
    format!(
        "{}  {outcome}{retries}  {sql}",
        field("total=").unwrap_or("?")
    )
}

fn view(text: &str) -> Vec<String> {
    let lines: Vec<_> = text.lines().filter_map(parts).collect();
    let Some(start) = lines
        .iter()
        .rposition(|(_, _, m)| m.starts_with("sync start "))
    else {
        return Vec::new();
    };
    let pid = lines[start].1;
    lines[start..]
        .iter()
        .filter(|l| l.1 == pid)
        .map(|(time, _, msg)| format!("{time}  {}", compact(msg)))
        .collect()
}

pub fn secs(d: Duration) -> String {
    format!("{:.3}s", d.as_secs_f64())
}

fn stamp(since_epoch: Duration) -> String {
    format!(
        "{}.{:03}Z",
        format_epoch(&since_epoch.as_secs().to_string()),
        since_epoch.subsec_millis()
    )
}

/// Appends one timestamped line; the process id tells concurrent syncs apart.
pub fn line(msg: &str) {
    let Some(Some(file)) = FILE.get() else { return };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let msg = msg.replace('\n', " ");
    // One write per line so concurrent writers do not interleave.
    let text = format!("{} pid={} {msg}\n", stamp(now), std::process::id());
    let _ = (&*file).write_all(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_last_run_of_one_process_in_short_lines() {
        let text = "\
2026-12-11 10:00:00.000Z pid=1 sync start profile=old
2026-12-11 11:00:00.000Z pid=2 sync start profile=default
2026-12-11 11:00:00.500Z pid=3 connect 0.100s ok=true
2026-12-11 11:00:01.000Z pid=2 query total=0.900s server=0.800s download=0.100s rows=7 chunks=0 polls=0 retries=2 id=x sql=SHOW ROLES
";
        assert_eq!(
            view(text),
            [
                "11:00:00.000  sync start profile=default",
                "11:00:01.000  0.900s  rows=7 retries=2  SHOW ROLES",
            ]
        );
    }

    #[test]
    fn stamps_in_utc_with_milliseconds() {
        assert_eq!(
            stamp(Duration::from_millis(1_700_000_000_007)),
            "2023-11-14 22:13:20.007Z"
        );
    }
}
