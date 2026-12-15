//! Operational JSON-line logs in `%LOCALAPPDATA%\Prism\logs`. Each log keeps at
//! most `MAX_BYTES`; past that it moves to `<name>.old.log` and starts again.
//! File I/O: call these off the UI thread. `debug_trace` is the debug-build trace.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::Serialize;

const MAX_BYTES: u64 = 256 * 1024;
static WRITE_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Prism").join("logs"))
}

/// Appends `record` as one JSON line to `<dir>\<name>.log`.
pub(crate) fn append(dir: &Path, name: &str, record: &impl Serialize) {
    let Ok(mut line) = serde_json::to_vec(record) else {
        return;
    };
    line.push(b'\n');
    let line_len = line.len() as u64;
    if line_len > MAX_BYTES {
        return;
    }
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    if std::fs::create_dir_all(dir).is_err() {
        return;
    }
    let path = dir.join(format!("{name}.log"));
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES - line_len)
        && std::fs::rename(&path, dir.join(format!("{name}.old.log"))).is_err()
    {
        return;
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = file.write_all(&line);
    }
}

/// Records an error that has no caller to report it to (start-up and
/// background work) in `errors.log`.
pub(crate) fn error(context: &str, error: &str) {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Record<'a> {
        unix_ms: u128,
        version: &'a str,
        context: &'a str,
        error: &'a str,
    }
    debug_trace(&format!("{context}: {error}"));
    if let Some(dir) = dir() {
        append(&dir, "errors", &Record { unix_ms: unix_ms(), version: env!("CARGO_PKG_VERSION"), context, error });
    }
}

/// Writes to stderr in debug builds when `PRISM_DEBUG=1`.
#[cfg(debug_assertions)]
pub fn debug_trace(message: &str) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("PRISM_DEBUG").is_some_and(|value| value == "1")) {
        let _ = writeln!(std::io::stderr(), "{} {message}", unix_ms());
    }
}

#[cfg(not(debug_assertions))]
pub fn debug_trace(_message: &str) {}

pub(crate) fn unix_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_log_rotates_and_a_blocked_rotation_does_not_grow_it() {
        let dir = std::env::temp_dir().join(format!("prism-log-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let current = dir.join("test.log");
        let previous = dir.join("test.old.log");
        let full = vec![b'x'; MAX_BYTES as usize];
        std::fs::write(&current, &full).unwrap();
        std::fs::write(&previous, b"older").unwrap();
        append(&dir, "test", &"new");
        assert_eq!(std::fs::read_to_string(&current).unwrap(), "\"new\"\n");
        assert_eq!(std::fs::metadata(&previous).unwrap().len(), MAX_BYTES);

        std::fs::write(&current, &full).unwrap();
        std::fs::remove_file(&previous).unwrap();
        std::fs::create_dir(&previous).unwrap();
        append(&dir, "test", &"blocked");
        assert_eq!(std::fs::metadata(&current).unwrap().len(), MAX_BYTES);

        std::fs::remove_file(current).unwrap();
        std::fs::remove_dir(previous).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
