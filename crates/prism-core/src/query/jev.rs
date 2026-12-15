//! Offline intent phrase matching: a static phrase table plus a local JSON
//! cache (`intent-cache.json`) of accepted (query, action) pairs.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAX_CACHED_INTENTS: usize = 500;

/// Distilled natural-language phrases mapped to catalog action ids.
const PHRASES: &[(&str, &str)] = &[
    ("my eyes hurt", "settings.nightlight"),
    ("eyes hurt", "settings.nightlight"),
    ("too bright", "settings.nightlight"),
    ("screen is too bright", "settings.nightlight"),
    ("blue light", "settings.nightlight"),
    ("reduce blue light", "settings.nightlight"),
    ("night mode", "settings.nightlight"),
    ("warm the screen", "settings.nightlight"),
    ("kill audio", "audio.mute"),
    ("kill the audio", "audio.mute"),
    ("shut up", "audio.mute"),
    ("silence", "audio.mute"),
    ("no sound", "audio.mute"),
    ("stop the sound", "audio.mute"),
    ("restore audio", "audio.unmute"),
    ("bring the sound back", "audio.unmute"),
    ("sound on", "audio.unmute"),
    ("clean space", "settings.storagepolicies"),
    ("free space", "settings.storagepolicies"),
    ("free up space", "settings.storagepolicies"),
    ("disk is full", "settings.storagepolicies"),
    ("disk full", "settings.storagepolicies"),
    ("clean up disk", "settings.storagepolicies"),
    ("go to sleep", "power.sleep"),
    ("put to sleep", "power.sleep"),
    ("sleep now", "power.sleep"),
    ("lock the pc", "power.lock"),
    ("lock pc", "power.lock"),
    ("lock computer", "power.lock"),
    ("turn off the computer", "power.shutdown"),
    ("reboot", "power.restart"),
    ("check for updates", "settings.windowsupdate"),
    ("high dynamic range", "settings.hdr"),
    ("pair a device", "settings.bluetooth"),
    ("connect bluetooth", "settings.bluetooth"),
];

#[derive(Default)]
struct IntentInner {
    path: Option<PathBuf>,
    map: HashMap<String, String>,
    loaded: bool,
}

#[derive(Default)]
pub struct IntentStore {
    inner: Mutex<IntentInner>,
}

impl IntentStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_path(&self, path: PathBuf) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.path = Some(path);
            inner.loaded = false;
        }
    }

    pub fn lookup(&self, phrase: &str) -> Option<String> {
        let normalized = normalize_phrase(phrase);
        if normalized.is_empty() {
            return None;
        }
        let mut inner = self.inner.lock().ok()?;
        inner.ensure_loaded();
        inner.map.get(&normalized).cloned()
    }

    pub fn remember(&self, phrase: &str, action_id: &str) -> Result<(), String> {
        if super::catalog::get(action_id).is_none() {
            return Err(format!("unknown action id '{action_id}'"));
        }
        let normalized = normalize_phrase(phrase);
        if normalized.is_empty() {
            return Ok(());
        }
        let mut inner = self.inner.lock().map_err(|error| error.to_string())?;
        inner.ensure_loaded();
        if inner.map.len() >= MAX_CACHED_INTENTS && !inner.map.contains_key(&normalized) {
            if let Some(evict) = inner.map.keys().next().cloned() {
                inner.map.remove(&evict);
            }
        }
        inner.map.insert(normalized, action_id.to_string());
        if let Some(path) = &inner.path {
            let json = serde_json::to_vec(&inner.map).map_err(|error| error.to_string())?;
            crate::win32::write_atomic(path, &json).map_err(String::from)?;
        }
        Ok(())
    }
}

impl IntentInner {
    fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        if let Some(path) = &self.path {
            self.map = load_pairs(path);
        }
    }
}

pub fn resolve(query: &str, store: &IntentStore) -> Option<&'static str> {
    let normalized = normalize_phrase(query);
    if normalized.is_empty() {
        return None;
    }
    if let Some(id) = store.lookup(&normalized) {
        if let Some(action) = super::catalog::get(&id) {
            return Some(action.id);
        }
    }
    map_static(&normalized)
}

pub fn map_static(normalized: &str) -> Option<&'static str> {
    for (phrase, action_id) in PHRASES {
        if *phrase == normalized {
            return Some(*action_id);
        }
    }
    let tokens: Vec<&str> = normalized.split_whitespace().collect();
    if tokens.len() < 2 {
        return None;
    }
    let mut best: Option<(&'static str, usize)> = None;
    for (phrase, action_id) in PHRASES {
        let phrase_tokens: Vec<&str> = phrase.split_whitespace().collect();
        if phrase_tokens.len() < 2 || tokens.len() < phrase_tokens.len() {
            continue;
        }
        if tokens.windows(phrase_tokens.len()).any(|window| window == phrase_tokens.as_slice()) {
            let rank = phrase_tokens.len();
            if best.is_none_or(|(_, current)| rank > current) {
                best = Some((*action_id, rank));
            }
        }
    }
    best.map(|(id, _)| id)
}

pub fn normalize_phrase(value: &str) -> String {
    value
        .split_whitespace()
        .map(|token| {
            token
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn load_pairs(path: &Path) -> HashMap<String, String> {
    let Ok(bytes) = fs::read(path) else {
        return HashMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str) -> PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/intent-store-tests");
        fs::create_dir_all(&dir).expect("test folder");
        let path = dir.join(format!("{name}.json"));
        let _ = fs::remove_file(&path);
        path
    }

    #[test]
    fn resolves_static_phrases_and_subsequences() {
        let store = IntentStore::new();
        assert_eq!(resolve("My eyes hurt!", &store), Some("settings.nightlight"));
        assert_eq!(resolve("please kill the audio now", &store), Some("audio.mute"));
        assert_eq!(resolve("unrelated query", &store), None);
    }

    #[test]
    fn remembered_intents_survive_restart() {
        let path = temp_file("round-trip");
        let first = IntentStore::new();
        first.set_path(path.clone());
        first.remember("dim display", "settings.nightlight").unwrap();
        assert!(first.remember("dim display", "does.not.exist").is_err());

        let second = IntentStore::new();
        second.set_path(path);
        assert_eq!(resolve("Dim Display!", &second), Some("settings.nightlight"));
    }

    #[test]
    fn corrupt_file_falls_back_to_empty() {
        let path = temp_file("corrupt");
        fs::write(&path, b"not json").unwrap();
        let store = IntentStore::new();
        store.set_path(path);
        assert_eq!(store.lookup("anything"), None);
    }
}
