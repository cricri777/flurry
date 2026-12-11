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
    fn stamps_in_utc_with_milliseconds() {
        assert_eq!(
            stamp(Duration::from_millis(1_700_000_000_007)),
            "2023-11-14 22:13:20.007Z"
        );
    }
}
