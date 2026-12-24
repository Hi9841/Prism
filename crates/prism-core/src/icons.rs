//! Icons of apps and Windows tools: PNG files in the icon folder, named by a
//! key. The lists hold only the key. A row that shows reads its file, so an
//! app list costs no memory and no space for its images, and `apps.json` holds
//! none either.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The icon of an app or of a Windows tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Icon {
    /// A PNG file in the icon folder.
    File(IconFile),
    /// A data URL: from a parity fixture, or from an `apps.json` of 1.1.0 and
    /// before.
    Data(Arc<str>),
}

/// The name of an icon file. Each kind has its own names, because the scan of
/// one kind deletes the files that it does not use.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IconFile {
    kind: IconKind,
    key: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IconKind {
    /// `<16 hex digits>.png`, as every version of Prism names them.
    App,
    /// `t<16 hex digits>.png`.
    Tool,
}

impl IconFile {
    fn stem(self) -> String {
        match self.kind {
            IconKind::App => format!("{:016x}", self.key),
            IconKind::Tool => format!("t{:016x}", self.key),
        }
    }

    fn parse(stem: &str) -> Option<Self> {
        let (kind, digits) = match stem.strip_prefix('t') {
            Some(digits) => (IconKind::Tool, digits),
            None => (IconKind::App, stem),
        };
        let is_hex = digits.len() == 16 && digits.bytes().all(|byte| byte.is_ascii_hexdigit());
        let key = is_hex.then(|| u64::from_str_radix(digits, 16).ok())??;
        Some(Self { kind, key })
    }

    fn path(self, folder: &Path) -> PathBuf {
        folder.join(self.stem()).with_extension("png")
    }

    /// The PNG, or `None` when the file is gone.
    pub fn read(self) -> Option<Vec<u8>> {
        std::fs::read(self.path(&folder())).ok()
    }
}

impl Icon {
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Data(url) if url.is_empty())
    }
}

impl Serialize for Icon {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::File(file) => serializer.serialize_str(&file.stem()),
            Self::Data(url) => serializer.serialize_str(url),
        }
    }
}

impl<'de> Deserialize<'de> for Icon {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(IconFile::parse(&text).map_or_else(|| Self::Data(text.into()), Self::File))
    }
}

/// The folder of the icon files, next to `apps.json`.
pub(crate) fn folder() -> PathBuf {
    crate::host::data_dir().join("icons")
}

/// The icon files of one kind while a scan runs.
pub(crate) struct IconCache {
    /// `None`: the icons become data URLs, and nothing is written (the
    /// offline tools and the tests).
    folder: Option<PathBuf>,
    kind: IconKind,
    /// The files that this scan uses. [`IconCache::prune`] deletes the rest:
    /// icons of removed apps and of app versions that were replaced.
    used: RefCell<HashSet<String>>,
}

impl IconCache {
    pub(crate) fn new(folder: Option<PathBuf>, kind: IconKind) -> Self {
        Self { folder, kind, used: RefCell::new(HashSet::new()) }
    }

    /// The icon named by `key`, a text that must change when the icon can
    /// change. `extract` reads the PNG from Windows when no file has the name.
    pub(crate) fn get(&self, key: &str, extract: impl FnOnce() -> Option<Vec<u8>>) -> Option<Icon> {
        let file = IconFile { kind: self.kind, key: crate::fnv1a_64(key.as_bytes()) };
        if self.has(file) { Some(self.used_file(file)) } else { extract().map(|png| self.add(file, &png)) }
    }

    /// The icon of a PNG that was read from Windows, named by its content.
    pub(crate) fn put(&self, png: &[u8]) -> Icon {
        let file = IconFile { kind: self.kind, key: crate::fnv1a_64(png) };
        if self.has(file) { self.used_file(file) } else { self.add(file, png) }
    }

    fn has(&self, file: IconFile) -> bool {
        self.folder.as_ref().is_some_and(|folder| file.path(folder).is_file())
    }

    fn used_file(&self, file: IconFile) -> Icon {
        self.used.borrow_mut().insert(file.stem());
        Icon::File(file)
    }

    fn add(&self, file: IconFile, png: &[u8]) -> Icon {
        // Whole or not at all: a half file would be the icon for good.
        let written = self.folder.as_ref().map(|folder| crate::win32::write_atomic(&file.path(folder), png));
        match written {
            Some(Ok(())) => self.used_file(file),
            failed => {
                if let Some(Err(error)) = failed {
                    crate::logs::debug_trace(&format!("icon-write-error {error}"));
                }
                Icon::Data(format!("data:image/png;base64,{}", BASE64.encode(png)).into())
            }
        }
    }

    /// Deletes the files of this kind that the scan did not use. Call it only
    /// after a full scan.
    pub(crate) fn prune(&self) {
        let used = self.used.borrow();
        let Some(folder) = &self.folder else { return };
        for (path, file) in icon_files(folder) {
            if file.kind == self.kind && !used.contains(&file.stem()) {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn icon_files(folder: &Path) -> impl Iterator<Item = (PathBuf, IconFile)> {
    std::fs::read_dir(folder).into_iter().flatten().flatten().filter_map(|entry| {
        let path = entry.path();
        let is_png = path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("png"));
        let file = IconFile::parse(path.file_stem()?.to_str()?)?;
        is_png.then_some((path, file))
    })
}

/// True when a file of `icons` is not in `folder` (a restored or cleaned data
/// folder): the list needs a scan. One read of the folder.
pub(crate) fn any_missing<'a>(folder: &Path, icons: impl Iterator<Item = &'a Icon>) -> bool {
    let mut wanted = icons.filter_map(|icon| match icon {
        Icon::File(file) => Some(*file),
        Icon::Data(_) => None,
    });
    let Some(first) = wanted.next() else { return false };
    let present: HashSet<IconFile> = icon_files(folder).map(|(_, file)| file).collect();
    !present.contains(&first) || wanted.any(|file| !present.contains(&file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_folder(name: &str) -> PathBuf {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/icon-tests").join(name);
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).expect("test folder");
        folder
    }

    #[test]
    fn an_icon_is_a_name_or_a_data_url_in_json() {
        let json = r#"["00ff00ff00ff00ff","t0123456789abcdef","data:image/png;base64,AAAA","short"]"#;
        let icons: Vec<Icon> = serde_json::from_str(json).unwrap();
        assert!(matches!(icons[0], Icon::File(IconFile { kind: IconKind::App, key: 0x00ff_00ff_00ff_00ff })));
        assert!(matches!(icons[1], Icon::File(IconFile { kind: IconKind::Tool, .. })));
        assert!(matches!(&icons[2], Icon::Data(url) if url.starts_with("data:")));
        assert!(matches!(&icons[3], Icon::Data(_)));
        assert_eq!(serde_json::to_string(&icons).unwrap(), json);
    }

    #[test]
    fn an_icon_is_extracted_once_and_pruned_with_its_own_kind() {
        let folder = temp_folder("prune");
        let apps = IconCache::new(Some(folder.clone()), IconKind::App);
        let tools = IconCache::new(Some(folder.clone()), IconKind::Tool);
        let app = apps.get("notepad|1", || Some(vec![1, 2, 3])).unwrap();
        assert_eq!(apps.get("notepad|1", || panic!("the file is there")), Some(app.clone()));
        let tool = tools.put(&[4]);
        assert_eq!(tools.put(&[4]), tool);
        assert_ne!(app, tool);
        assert_eq!(apps.get("no icon", || None), None);
        assert!(!any_missing(&folder, [&app, &tool].into_iter()));

        // The next scan sees another version of the app, and no tool.
        let next = IconCache::new(Some(folder.clone()), IconKind::App);
        let updated = next.get("notepad|2", || Some(vec![5])).unwrap();
        next.prune();
        assert!(any_missing(&folder, [&app].into_iter()));
        assert!(!any_missing(&folder, [&updated, &tool].into_iter()));
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        // Without a folder an icon is its data.
        assert!(matches!(IconCache::new(None, IconKind::App).put(&[4]), Icon::Data(_)));
    }
}
