//! Opt-in timings for a single benchmark process. One JSON line per event,
//! up to 2 MiB per file. Use a fresh `PRISM_PERF_LOG` path for each run.

use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static LOG_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
static WRITE_LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PerfEvent<'a> {
    unix_ms: u128,
    event: &'a str,
    duration_ms: f64,
    detail: String,
}

pub fn start() -> Option<Instant> {
    log_path().map(|_| Instant::now())
}

pub fn finish<F>(started: Option<Instant>, event: &str, detail: F)
where
    F: FnOnce() -> String,
{
    let Some(started) = started else {
        return;
    };
    let Some(path) = log_path() else { return };
    let record = PerfEvent {
        unix_ms: crate::logs::unix_ms(),
        event,
        duration_ms: started.elapsed().as_secs_f64() * 1_000.0,
        detail: detail(),
    };
    write_event(path, &record, MAX_BYTES);
}

fn log_path() -> Option<&'static Path> {
    LOG_PATH
        .get_or_init(|| {
            std::env::var_os("PRISM_PERF_LOG")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .as_deref()
}

fn write_event(path: &Path, record: &PerfEvent<'_>, max_bytes: u64) {
    let Ok(mut line) = serde_json::to_vec(record) else {
        return;
    };
    line.push(b'\n');
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };
    if file.metadata().is_ok_and(|meta| meta.len().saturating_add(line.len() as u64) <= max_bytes) {
        let _ = file.write_all(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_timing_does_not_build_details() {
        finish(None, "test", || panic!("disabled timing evaluated its details"));
    }

    #[test]
    fn the_size_limit_keeps_complete_events() {
        let path = std::env::temp_dir().join(format!("prism-perf-{}.jsonl", std::process::id()));
        std::fs::write(&path, []).unwrap();
        let record = PerfEvent { unix_ms: 1, event: "test", duration_ms: 2.0, detail: String::new() };
        let line_bytes = serde_json::to_vec(&record).unwrap().len() as u64 + 1;
        for _ in 0..3 {
            write_event(&path, &record, line_bytes * 2);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!(text.len() as u64, line_bytes * 2);
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            assert_eq!(serde_json::from_str::<serde_json::Value>(line).unwrap()["event"], "test");
        }
    }
}
