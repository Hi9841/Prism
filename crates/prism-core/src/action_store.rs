//! The lists that Prism reads from Windows for its action hits (the Windows
//! tools, the settings), saved in the data folder.
//!
//! To read them takes about 0.6 s of CPU each, and the shell code that it loads
//! keeps 22 MB of memory for as long as the process runs. They change only with
//! Windows itself, so a start takes the saved list and checks the facts that it
//! was made from.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Registry::{HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

use crate::icons::{IconCache, IconKind};
use crate::query::actions::{Action, ActionIndex};
use crate::reader::List;
use crate::win32::registry;

/// Bump when the entries or their meaning change.
const VERSION: u32 = 1;
/// A list older than this is read again, for what no fact covers (a pen or a
/// fingerprint reader adds a Control Panel item).
const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

pub(crate) struct ActionStore {
    list: List,
    /// The list is `<name>.json` in the data folder.
    name: &'static str,
    read: fn(&mut Reading) -> Vec<Action>,
    index: RwLock<Option<Arc<ActionIndex>>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    version: u32,
    saved_at: u64,
    facts: Facts,
    actions: Vec<Action>,
}

impl ActionStore {
    pub(crate) const fn new(list: List, name: &'static str, read: fn(&mut Reading) -> Vec<Action>) -> Self {
        Self { list, name, read, index: RwLock::new(None) }
    }

    /// Takes the saved list, and reads a new one when it is no longer right.
    pub(crate) fn warm(&self, folder: &Path) {
        if !self.load(folder) {
            self.read_again(folder);
        }
    }

    /// Reads the list from Windows into its file, and takes it.
    pub(crate) fn read_again(&self, folder: &Path) {
        let read = crate::reader::read(folder, self.list);
        self.load(folder);
        match read {
            // The shell code that failed there would fail here too.
            Err(error) => crate::logs::error("read a list from Windows", &error),
            Ok(()) if self.cached().is_some() => {}
            // The reader could not write its file (a full disk, a folder
            // without rights): the list for this run.
            Ok(()) => drop(self.refresh()),
        }
    }

    /// The list, or `None` until the first one is loaded or read.
    pub(crate) fn cached(&self) -> Option<Arc<ActionIndex>> {
        self.index.read().ok()?.clone()
    }

    fn publish(&self, actions: Vec<Action>) -> Arc<ActionIndex> {
        let index = Arc::new(ActionIndex::new(actions));
        if let Ok(mut slot) = self.index.write() {
            *slot = Some(index.clone());
        }
        index
    }

    /// Reads the list from Windows, and writes nothing.
    pub(crate) fn refresh(&self) -> Arc<ActionIndex> {
        self.publish((self.read)(&mut Reading::new(None)))
    }

    /// Reads the list from Windows into its file.
    pub(crate) fn save(&self, folder: &Path) -> Result<(), String> {
        let mut reading = Reading::new(Some(folder.join("icons")));
        reading.facts.value("windows", "");
        let actions = (self.read)(&mut reading);
        let saved = Saved { version: VERSION, saved_at: unix_seconds(), facts: reading.facts, actions };
        let json = serde_json::to_vec(&saved).map_err(|error| error.to_string())?;
        crate::win32::write_atomic(&self.path(folder), &json).map_err(String::from)
    }

    /// Takes the saved list, also an old one: it is close to right, and the
    /// caller reads a new one when this returns false.
    pub(crate) fn load(&self, folder: &Path) -> bool {
        let saved = std::fs::read(self.path(folder)).ok();
        let saved = saved.and_then(|bytes| serde_json::from_slice::<Saved>(&bytes).ok());
        let Some(saved) = saved.filter(|saved| saved.version == VERSION) else { return false };
        let icons = saved.actions.iter().filter_map(|action| action.icon.as_ref());
        let current = unix_seconds().abs_diff(saved.saved_at) < MAX_AGE.as_secs()
            && !crate::icons::any_missing(&folder.join("icons"), icons);
        self.publish(saved.actions);
        current && saved.facts.hold()
    }

    fn path(&self, folder: &Path) -> PathBuf {
        folder.join(self.name).with_extension("json")
    }
}

/// What a source uses while it reads its list.
pub(crate) struct Reading {
    pub facts: Facts,
    pub icons: IconCache,
}

impl Reading {
    fn new(icon_folder: Option<PathBuf>) -> Self {
        Self { facts: Facts::default(), icons: IconCache::new(icon_folder, IconKind::Tool) }
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// What a list was made from: things of this PC that decide which entries it
/// has, by kind and name, each with its value at that time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Facts(BTreeMap<String, String>);

impl Facts {
    /// The value of a fact now, and a note that the list depends on it.
    pub(crate) fn value(&mut self, kind: &str, subject: &str) -> &str {
        self.0.entry(format!("{kind} {subject}")).or_insert_with(|| value_of(kind, subject))
    }

    pub(crate) fn is_file(&mut self, path: &Path) -> bool {
        self.value("file", &path.to_string_lossy()) == YES
    }

    /// True while every fact has the value that it had.
    fn hold(&self) -> bool {
        self.0.iter().all(|(fact, value)| {
            let (kind, subject) = fact.split_once(' ').unwrap_or((fact, ""));
            let now = value_of(kind, subject);
            if now != *value {
                crate::logs::debug_trace(&format!("saved-list-fact {fact}: {value} -> {now}"));
            }
            now == *value
        })
    }
}

pub(crate) const YES: &str = "yes";

fn value_of(kind: &str, subject: &str) -> String {
    let yes = |holds: bool| if holds { YES } else { "no" }.to_string();
    match kind {
        // Its build, and the language of its texts.
        "windows" => {
            const VERSION_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
            let key = registry::Key::open_read(HKEY_LOCAL_MACHINE, VERSION_KEY);
            let text = |name: &str| key.as_ref().and_then(|key| registry::text(key.0, name)).unwrap_or_default();
            format!("{}.{} {}", text("CurrentBuildNumber"), text("UBR"), unsafe { GetUserDefaultUILanguage() })
        }
        "file" => yes(Path::new(subject).is_file()),
        // When the file was written, or when entries of the folder came or went.
        "modified" => {
            let modified = std::fs::metadata(subject).and_then(|folder| folder.modified()).ok();
            let since = modified.and_then(|time| time.duration_since(UNIX_EPOCH).ok());
            since.map_or_else(|| "none".to_string(), |time| time.as_nanos().to_string())
        }
        // When subkeys or values of the key came, went, or changed.
        "key" => split_registry_path(subject)
            .and_then(|(root, path)| registry::Key::open_read(root, path))
            .and_then(|key| registry::last_write(key.0))
            .map_or_else(|| "none".to_string(), |ticks| ticks.to_string()),
        "condition" => yes(crate::settings_index::condition_holds(subject)),
        _ => String::new(),
    }
}

/// `HKEY_LOCAL_MACHINE\path` or `HKLM\path`.
pub(crate) fn split_registry_path(path: &str) -> Option<(HKEY, &str)> {
    let (root, rest) = path.split_once('\\')?;
    let root = match root.to_ascii_uppercase().as_str() {
        "HKEY_LOCAL_MACHINE" | "HKLM" => HKEY_LOCAL_MACHINE,
        "HKEY_CURRENT_USER" | "HKCU" => HKEY_CURRENT_USER,
        "HKEY_CLASSES_ROOT" | "HKCR" => HKEY_CLASSES_ROOT,
        _ => return None,
    };
    Some((root, rest))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::query::actions::{ActionKind, Target};

    static READS: AtomicUsize = AtomicUsize::new(0);

    fn folder() -> PathBuf {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/action-store-tests");
        std::fs::create_dir_all(&folder).expect("test folder");
        folder
    }

    fn read(reading: &mut Reading) -> Vec<Action> {
        READS.fetch_add(1, Ordering::Relaxed);
        let switch = reading.facts.is_file(&folder().join("switch"));
        let action = |id: &str, target: Target| Action {
            kind: ActionKind::Tool,
            id: format!("windows.{id}"),
            title: format!("Tool {id}"),
            subtitle: "Windows tool".into(),
            keywords: vec!["one".into(), "two words".into()],
            icon_key: "tool".into(),
            icon: None,
            target,
        };
        let mut actions = vec![
            action("a", Target::Command { file: "a.exe".into(), parameters: Some("/x".into()) }),
            action("b", Target::ShellItem { pidl: "AAAA".into(), parameter: "::{0}".into() }),
        ];
        if switch {
            actions.push(action("c", Target::ControlPanel("main.cpl".into())));
        }
        actions
    }

    #[test]
    fn a_saved_list_is_current_until_a_fact_changes() {
        let folder = folder();
        let switch = folder.join("switch");
        let _ = std::fs::remove_file(&switch);
        let _ = std::fs::remove_file(folder.join("saved.json"));
        let first = ActionStore::new(List::Tools, "saved", read);
        assert!(!first.load(&folder), "no file yet");
        assert!(first.cached().is_none());
        first.save(&folder).unwrap();
        let reads = READS.load(Ordering::Relaxed);

        // The next start takes the list without a read of Windows.
        let next = ActionStore::new(List::Tools, "saved", read);
        assert!(next.load(&folder));
        let index = next.cached().unwrap();
        assert_eq!(index.len(), 2);
        let entry = index.find("windows.a").unwrap();
        assert_eq!((entry.title(), entry.keywords()), ("Tool a", "one\ntwo words"));
        assert_eq!(entry.target(), Target::Command { file: "a.exe".into(), parameters: Some("/x".into()) });
        assert_eq!(READS.load(Ordering::Relaxed), reads);

        // A fact changed: the old list shows until the new one is there.
        std::fs::write(&switch, b"").unwrap();
        let changed = ActionStore::new(List::Tools, "saved", read);
        assert!(!changed.load(&folder));
        assert_eq!(changed.cached().unwrap().len(), 2);
        changed.save(&folder).unwrap();
        assert!(changed.load(&folder));
        assert_eq!(changed.cached().unwrap().len(), 3);

        // A damaged file is as no file.
        std::fs::write(folder.join("saved.json"), b"{\"version\":1,").unwrap();
        assert!(!ActionStore::new(List::Tools, "saved", read).load(&folder));
        let _ = std::fs::remove_file(&switch);
    }

    #[test]
    fn facts_name_what_they_are_about() {
        let mut facts = Facts::default();
        assert!(!facts.value("windows", "").starts_with('.'), "{facts:?}");
        assert_ne!(facts.value("key", r"HKLM\SOFTWARE\Microsoft"), "none");
        assert_eq!(facts.value("key", r"HKLM\SOFTWARE\no such key"), "none");
        assert_eq!(facts.value("modified", r"C:\no such folder"), "none");
        assert!(facts.hold());
    }
}
