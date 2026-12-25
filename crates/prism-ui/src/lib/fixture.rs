//! Parity fixture: canned backend answers for `prism --parity` captures. The
//! shipping app never installs one.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Fixture {
    pub version: String,
    pub system_theme: String,
    pub state: Value,
    pub apps: Vec<Value>,
    pub quick_access: Value,
    pub existing_paths: Vec<String>,
    pub thumbnails: HashMap<String, String>,
    pub files: HashMap<String, Value>,
    /// Rows of `files` whose file is gone from the disk.
    pub gone_files: Vec<String>,
    pub file_status: Value,
    pub phase1: HashMap<String, Value>,
    pub power_plans: HashMap<String, Value>,
    pub taskbar: Value,
    pub pinned_to_taskbar: Vec<String>,
    /// How long a launch or open call takes, as `ShellExecuteW` can on a slow
    /// or busy machine. Benchmarks only; 0 answers at once.
    pub launch_delay_ms: u64,
    /// How long a file search takes: its rows then arrive after the others, as
    /// they do from the real index. 0 answers at once.
    pub file_delay_ms: u64,
}

static FIXTURE: OnceLock<Fixture> = OnceLock::new();
static CALLS: std::sync::Mutex<Vec<Value>> = std::sync::Mutex::new(Vec::new());

/// Records a backend or window call (parity runs compare them with the original's).
pub fn record(cmd: &str, args: Value) {
    if get().is_some() {
        CALLS.lock().unwrap_or_else(|e| e.into_inner()).push(json!({ "cmd": cmd, "args": args }));
    }
}

pub fn take_calls() -> Vec<Value> {
    std::mem::take(&mut *CALLS.lock().unwrap_or_else(|e| e.into_inner()))
}

pub fn install(fixture: Fixture) {
    let _ = FIXTURE.set(fixture);
}

pub fn get() -> Option<&'static Fixture> {
    FIXTURE.get()
}

impl Fixture {
    fn status(&self) -> Value {
        if self.file_status.is_null() {
            json!({"ready": true, "indexing": false, "volumes": [{"drive": "C:\\", "state": "ready", "indexedCount": 1}], "totalIndexed": 1})
        } else {
            self.file_status.clone()
        }
    }

    /// `search_files`: the canned response for the normalized query, else no matches.
    pub fn search_files(&self, query: &str) -> Value {
        let key = query.trim().to_lowercase();
        let status = self.status();
        let mut response = self.files.get(&key).cloned().unwrap_or_else(|| json!({ "items": [], "pathBrowse": false }));
        if let (Some(response), Some(status)) = (response.as_object_mut(), status.as_object()) {
            for (k, v) in status {
                response.entry(k.clone()).or_insert(v.clone());
            }
            response.entry("items").or_insert(json!([]));
            response.entry("pathBrowse").or_insert(json!(false));
        }
        response
    }

    /// The canned reply, or one for no query: then the palette searches the
    /// fixture's apps itself, with the same scorer.
    pub fn phase1(&self, query: &str) -> Value {
        let key = query.trim().to_lowercase();
        match self.phase1.get(&key) {
            Some(canned) => {
                let mut response = canned.clone();
                response["query"] = json!(query);
                response
            }
            None => json!({"query": "", "windows": [], "apps": [], "actions": []}),
        }
    }

    pub fn power_plans(&self, query: &str) -> Value {
        let key = query.trim().to_lowercase();
        self.power_plans.get(&key).cloned().unwrap_or_else(|| json!([]))
    }

    pub fn thumbnails(&self, paths: &[String]) -> Vec<Option<String>> {
        paths.iter().map(|p| self.thumbnails.get(p).cloned()).collect()
    }

    pub fn existing(&self, paths: &[String]) -> Vec<String> {
        paths.iter().filter(|p| self.existing_paths.contains(p)).cloned().collect()
    }
}
