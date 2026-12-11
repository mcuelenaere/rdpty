//! Lightweight file + optional stderr logger for `rdpty`.
//!
//! Because tray mode runs under `windows_subsystem = "windows"` (no console),
//! all diagnostics are written to `%LOCALAPPDATA%\rdpty\rdpty.log` (rotating
//! once the file exceeds 512 KiB) and can be opened directly from the tray menu.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_LOG_BYTES: u64 = 512 * 1024;

static STDERR_ENABLED: AtomicBool = AtomicBool::new(true);
static LOG_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static LOG_PATH_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Configure whether log lines are also echoed to `stderr`.
pub fn set_stderr_enabled(enabled: bool) {
    STDERR_ENABLED.store(enabled, Ordering::Relaxed);
}

/// Return the default log file path (`%LOCALAPPDATA%\rdpty\rdpty.log` on Windows).
pub fn log_file_path() -> PathBuf {
    if let Some(p) = LOG_PATH_OVERRIDE.get() {
        return p.clone();
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.is_empty() {
            return PathBuf::from(local_app_data)
                .join("rdpty")
                .join("rdpty.log");
        }
    }
    std::env::temp_dir().join("rdpty.log")
}

/// Ensure the log file (and its parent directory) exists so "Open Log File"
/// always opens a valid file even before the first error occurs.
pub fn ensure_log_file() -> PathBuf {
    let path = log_file_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if !path.exists() {
        let _ = OpenOptions::new().create(true).append(true).open(&path);
    }
    path
}

pub fn info(msg: &str) {
    write_entry("INFO", msg);
}

pub fn error(msg: &str) {
    write_entry("ERROR", msg);
}

fn write_entry(level: &str, msg: &str) {
    let ts = format_utc_now();
    let line = format!("[{ts}] [{level}] {msg}\n");

    if STDERR_ENABLED.load(Ordering::Relaxed) {
        eprintln!("[rdpty] {msg}");
    }

    let lock = LOG_LOCK.get_or_init(|| Mutex::new(()));
    let _guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    let path = log_file_path();
    let _ = append_with_rotation(&path, line.as_bytes(), MAX_LOG_BYTES);
}

fn append_with_rotation(path: &Path, bytes: &[u8], max_bytes: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= max_bytes {
            let rotated = path.with_extension("log.old");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(path, &rotated);
        }
    }

    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(bytes)?;
    Ok(())
}

/// Deduplicates repeated identical retry errors so background polling does not
/// flood the log file when an RDP client does not implement the DVC channel.
#[derive(Debug, Default)]
pub struct ErrorDeduplicator {
    last_error: Option<String>,
    suppressed: u64,
}

impl ErrorDeduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an error. Returns `Some(message_to_log)` if it should be logged now.
    pub fn record(&mut self, err: &str) -> Option<String> {
        if self.last_error.as_deref() == Some(err) {
            self.suppressed += 1;
            return None;
        }
        let mut out = String::new();
        if self.suppressed > 0 {
            out.push_str(&format!(
                "(previous error repeated {} more time(s)) ",
                self.suppressed
            ));
            self.suppressed = 0;
        }
        out.push_str(err);
        self.last_error = Some(err.to_owned());
        Some(out)
    }

    /// Reset deduplication state (e.g. after a successful connection).
    pub fn reset(&mut self) -> Option<String> {
        let note = if self.suppressed > 0 {
            Some(format!(
                "previous error repeated {} more time(s) before recovery",
                self.suppressed
            ))
        } else {
            None
        };
        self.last_error = None;
        self.suppressed = 0;
        note
    }
}

fn format_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_secs_utc(secs)
}

/// Format Unix epoch seconds as `YYYY-MM-DDTHH:MM:SSZ` (UTC) without external crates.
fn format_unix_secs_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };

    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_known_utc_timestamps() {
        assert_eq!(format_unix_secs_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_unix_secs_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(format_unix_secs_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn error_deduplicator_suppresses_identical_errors() {
        let mut d = ErrorDeduplicator::new();
        assert_eq!(d.record("err A"), Some("err A".to_string()));
        assert_eq!(d.record("err A"), None);
        assert_eq!(d.record("err A"), None);
        assert_eq!(
            d.record("err B"),
            Some("(previous error repeated 2 more time(s)) err B".to_string())
        );
        assert_eq!(d.reset(), None);
        assert_eq!(d.record("err B"), Some("err B".to_string()));
    }

    #[test]
    fn rotates_log_when_threshold_exceeded() {
        let dir = std::env::temp_dir().join(format!("rdpty-log-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let log_path = dir.join("rdpty.log");
        let old_path = dir.join("rdpty.log.old");

        append_with_rotation(&log_path, b"0123456789", 10).unwrap();
        assert!(log_path.exists());
        assert!(!old_path.exists());

        append_with_rotation(&log_path, b"next", 10).unwrap();
        assert_eq!(fs::read_to_string(&old_path).unwrap(), "0123456789");
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "next");

        let _ = fs::remove_dir_all(&dir);
    }
}
