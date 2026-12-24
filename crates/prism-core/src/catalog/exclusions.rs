//! What the index leaves out: the rules, the built-in list, and the user's
//! file (`file-index-exclusions.txt`).
//!
//! A folder that a rule matches stays in the index as one entry, so a search
//! still finds it by name. Its contents are not in the index. Typing its path
//! lists it from the disk.
//!
//! The file is the whole list, one rule on each line. The user owns it:
//! - a line that the user adds always applies;
//! - a built-in line that the user deletes means "index that folder": no
//!   other built-in rule leaves that folder out, and no update brings the
//!   line back (`prism-defaults` in the file says what was offered already).

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::Path;

pub const EXCLUSIONS_FILE: &str = "file-index-exclusions.txt";

/// Stands for the user folder in a rule.
const HOME: &str = "<home>";
/// A folder is a cache when it holds a file `CACHEDIR.TAG` with this start
/// (<https://bford.info/cachedir/>). Cargo, uv, pytest, and others write it.
const CACHE_TAG_RULE: &str = "<cachedir.tag>";
pub const CACHE_TAG_FILE: &str = "cachedir.tag";
const CACHE_TAG_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// `<folder> <beside> <names>`: the folder has a neighbor with one of the names.
const BESIDE: &str = "<beside>";
/// `<path>\**\<name>`: a folder of that name at any depth below the path.
const ANY_DEPTH: &str = r"\**\";

// ---------------------------------------------------------------------------
// The built-in list
// ---------------------------------------------------------------------------

/// The version of `BUILT_IN`. Add 1 when a release changes the list.
const LIST_VERSION: u32 = 3;

/// One built-in rule and the list versions that have it.
struct BuiltIn {
    rule: &'static str,
    since: u32,
    /// The first version without the rule.
    until: u32,
}

const fn new(since: u32, rule: &'static str) -> BuiltIn {
    BuiltIn { rule, since, until: u32::MAX }
}

const fn retired(since: u32, until: u32, rule: &'static str) -> BuiltIn {
    BuiltIn { rule, since, until }
}

/// Every built-in rule so far, in groups. Version 1 is Prism 1.0.29, version 2
/// is 1.0.36. Prism's own data folder is a part of every version.
///
/// A rule here has to hold on any PC, and must not hide a folder that a person
/// made. So a word that people use (`build`, `target`, `lib`, `objects`) needs
/// a second sign: its parent folder, or a neighbor.
const BUILT_IN: &[(&str, &[BuiltIn])] = &[
    (
        "Windows",
        &[
            new(1, "$recycle.bin"),
            new(1, "system volume information"),
            new(1, r"c:\windows\winsxs"),
            new(1, r"c:\windows\installer"),
            new(2, r"c:\windows\servicing"),
            new(2, r"c:\windows\softwaredistribution"),
            new(2, r"c:\windows\assembly"),
            new(2, r"c:\windows\system32\driverstore"),
            new(2, r"c:\windows\syswow64\driverstore"),
            new(2, r"c:\windows\system32\catroot2"),
            new(2, r"c:\windows\logs"),
            new(2, r"c:\windows\temp"),
            new(2, r"c:\windows\prefetch"),
            new(2, r"c:\programdata\package cache"),
            new(1, r"c:\programdata\microsoft\windows\containers"),
            new(2, r"c:\programdata\microsoft\windows defender"),
            new(2, r"c:\programdata\microsoft\search"),
        ],
    ),
    (
        "Caches of apps and browsers",
        &[
            new(3, CACHE_TAG_RULE),
            new(2, r"<home>\.cache"),
            new(1, r"<home>\appdata\local\temp"),
            new(3, r"<home>\appdata\**\cache"),
            new(3, r"<home>\appdata\**\caches"),
            new(3, r"<home>\appdata\**\localcache"),
            new(3, r"<home>\appdata\**\tempstate"),
            new(3, r"<home>\appdata\**\inetcache"),
            new(3, r"<home>\appdata\**\service worker"),
            new(3, r"<home>\appdata\**\indexeddb"),
            new(3, r"<home>\appdata\**\crashpad"),
            new(3, "code cache"),
            new(3, "gpucache"),
            new(3, "cachestorage"),
            new(3, "cache_data"),
            // Version 2 left out everything of the Store apps, also their
            // settings files (Windows Terminal). The rules above take the caches.
            retired(2, 3, r"<home>\appdata\local\packages"),
            new(2, r"<home>\appdata\local\google\chrome\user data"),
            new(2, r"<home>\appdata\local\microsoft\edge\user data"),
            new(2, r"<home>\appdata\local\bravesoftware\brave-browser\user data"),
            new(2, r"<home>\appdata\local\mozilla\firefox\profiles"),
            new(2, r"<home>\appdata\local\crashdumps"),
            new(2, r"<home>\appdata\local\d3dscache"),
            new(2, r"<home>\appdata\local\nvidia"),
            new(2, r"<home>\appdata\local\amd"),
            new(2, r"<home>\appdata\roaming\code\cache"),
            new(2, r"<home>\appdata\roaming\code\cacheddata"),
            new(2, r"<home>\appdata\roaming\code\cachedextensionvsixs"),
            new(3, r"steamapps\shadercache"),
            new(3, r".minecraft\assets"),
            new(3, r"modrinthapp\meta"),
        ],
    ),
    (
        "Packages that tools download",
        &[
            new(1, "node_modules"),
            new(3, "bower_components"),
            new(3, "site-packages"),
            new(2, ".venv"),
            new(3, ".tox"),
            new(3, ".nox"),
            new(2, ".pnpm-store"),
            new(3, r".yarn\cache"),
            new(3, r".yarn\unplugged"),
            new(3, "_cacache"),
            new(2, r"<home>\.npm"),
            new(2, r"<home>\appdata\local\npm-cache"),
            new(2, r"<home>\appdata\roaming\npm-cache"),
            new(2, r"<home>\appdata\local\pnpm\store"),
            new(2, r"<home>\appdata\local\yarn"),
            new(2, r"<home>\.bun\install\cache"),
            new(3, r"<home>\appdata\local\deno"),
            new(2, r"<home>\appdata\local\pip"),
            new(2, r"<home>\appdata\local\uv\cache"),
            new(3, "pkgs <beside> python.exe"),
            new(1, r"<home>\.cargo\registry"),
            new(2, r"<home>\.cargo\git"),
            new(3, r".cargo\build-cache"),
            new(2, r"<home>\go\pkg\mod"),
            new(3, r"<home>\appdata\local\go-build"),
            new(1, r"<home>\.nuget\packages"),
            new(2, r"<home>\appdata\local\nuget"),
            new(3, r"microsoft sdks\nugetpackages"),
            new(3, r"microsoft sdks\uwpnugetpackages"),
            new(2, r"<home>\.m2\repository"),
            new(3, ".pub-cache"),
            new(3, "pods <beside> podfile"),
            new(3, r".vscode\extensions"),
            new(3, r".vscode-insiders\extensions"),
            new(3, r".cursor\extensions"),
            new(3, r".windsurf\extensions"),
        ],
    ),
    (
        "Libraries of compilers and SDKs",
        &[
            new(1, r"<home>\.rustup\toolchains"),
            new(3, r".rustup\tmp"),
            new(3, "lib <beside> python.exe | zig.exe"),
            new(3, "src <beside> go.env"),
            new(3, "test <beside> go.env"),
            new(3, ".konan"),
            new(3, r"android\sdk\platforms"),
            new(3, r"android\sdk\sources"),
            new(3, r"android\sdk\system-images"),
            new(3, r"android\sdk\ndk"),
            new(3, r"android\sdk\cmake"),
        ],
    ),
    (
        "Files that builds and tools write",
        &[
            new(1, ".git"),
            new(2, ".hg"),
            new(2, ".svn"),
            new(3, "objects <beside> head"),
            new(1, "__pycache__"),
            new(2, ".pytest_cache"),
            new(2, ".mypy_cache"),
            new(2, ".ruff_cache"),
            new(3, ".ipynb_checkpoints"),
            new(3, "target <beside> cargo.toml | pom.xml"),
            new(1, ".gradle"),
            new(3, r"build\intermediates"),
            new(3, r"build\.transforms"),
            new(3, r"build\generated"),
            new(3, r"build\classes"),
            new(3, r"build\kotlin"),
            new(3, r"build\tmp"),
            new(3, ".cxx"),
            new(3, "cmakefiles"),
            new(3, "_deps <beside> cmakecache.txt"),
            new(3, "obj <beside> *.csproj | *.fsproj | *.vbproj | *.vcxproj"),
            new(3, ".vs"),
            new(3, "library <beside> projectsettings"),
            new(3, "intermediate <beside> *.uproject"),
            new(3, "deriveddatacache <beside> *.uproject"),
            new(2, ".next"),
            new(2, ".nuxt"),
            new(2, ".turbo"),
            new(2, ".svelte-kit"),
            new(2, ".parcel-cache"),
            new(2, ".angular"),
            new(3, ".sass-cache"),
            new(3, ".dart_tool"),
            new(3, ".terraform"),
            new(3, ".zig-cache"),
            new(3, ".stack-work"),
            new(3, "dist-newstyle"),
            new(3, ".tmp"),
            new(3, ".system_generated"),
        ],
    ),
];

fn built_in() -> impl Iterator<Item = &'static BuiltIn> {
    BUILT_IN.iter().flat_map(|(_, group)| group.iter())
}

/// The built-in rules of a list version, with Prism's own data folder.
fn list_of(version: u32, app_data_dir: &Path) -> Vec<String> {
    let mut rules: Vec<String> = built_in()
        .filter(|entry| (entry.since..entry.until).contains(&version))
        .map(|entry| entry.rule.to_string())
        .collect();
    rules.push(app_data_dir.to_string_lossy().into_owned());
    rules
}

// ---------------------------------------------------------------------------
// Rules
// ---------------------------------------------------------------------------

/// Where a folder of a given name has to be. All texts are lowercase.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Place {
    Anywhere,
    /// The full path of the folder.
    Exactly(String),
    /// The path ends with this text. It starts with a separator.
    EndsWith(String),
    /// The path starts with this text. It ends with a separator.
    Below(String),
    /// The parent folder has an entry with one of these names (`*.ext` works).
    Beside(Vec<String>),
}

/// A set of rules, by the name of the folder: most folders have a name that no
/// rule is about, and one lookup says so.
#[derive(Clone, Debug, Default)]
struct Rules(HashMap<String, Vec<Place>>);

impl Rules {
    fn add(&mut self, line: &str, home: Option<&str>) {
        if let Some((name, place)) = parse_rule(line, home) {
            self.0.entry(name).or_default().push(place);
        }
    }

    fn matches(&self, folder: &Folder<'_>) -> bool {
        let Some(places) = self.0.get(folder.name) else { return false };
        places.iter().any(|place| match place {
            Place::Anywhere => true,
            Place::Exactly(path) => folder.path == path,
            Place::EndsWith(end) => folder.path.ends_with(end.as_str()),
            Place::Below(start) => folder.path.starts_with(start.as_str()),
            Place::Beside(names) => names.iter().any(|name| (folder.has_neighbor)(name)),
        })
    }
}

/// `line` in the form that rules compare: lowercase, `\` as the separator, no
/// `\\?\` prefix, no separator at the end, `<home>` filled in.
fn normalize(line: &str, home: Option<&str>) -> Option<String> {
    let mut text = line.trim().to_lowercase().replace('/', r"\");
    if text.contains(HOME) {
        text = text.replace(HOME, home?);
    }
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text).trim_end_matches('\\');
    (!text.is_empty()).then(|| text.to_string())
}

/// The folder name that a line is about, and where the folder has to be.
fn parse_rule(line: &str, home: Option<&str>) -> Option<(String, Place)> {
    let text = normalize(line, home)?;
    if let Some((folder, neighbors)) = text.split_once(BESIDE) {
        let names: Vec<String> =
            neighbors.split('|').map(|name| name.trim().to_string()).filter(|name| !name.is_empty()).collect();
        let folder = folder.trim();
        return (!folder.is_empty() && !names.is_empty()).then(|| (folder.to_string(), Place::Beside(names)));
    }
    if let Some((above, name)) = text.split_once(ANY_DEPTH) {
        return Some((name.to_string(), Place::Below(format!("{above}\\"))));
    }
    let Some((_, name)) = text.rsplit_once('\\') else {
        return Some((text, Place::Anywhere));
    };
    let name = name.to_string();
    let absolute = text.contains(':') || text.starts_with('\\');
    let place = if absolute { Place::Exactly(text) } else { Place::EndsWith(format!("\\{text}")) };
    Some((name, place))
}

/// A folder that is asked about.
pub struct Folder<'a> {
    /// The full path in lowercase, with no separator at the end.
    pub path: &'a str,
    /// The last part of `path`.
    pub name: &'a str,
    /// Does the parent folder have an entry like this (see `is_neighbor`)?
    pub has_neighbor: &'a dyn Fn(&str) -> bool,
}

/// True when the entry `name` is what a `<beside>` rule asks for: `wanted` is
/// a lowercase name, or `*.ext`.
pub fn is_neighbor(wanted: &str, name: &str) -> bool {
    match wanted.strip_prefix('*') {
        Some(end) => {
            name.len() > end.len()
                && name.as_bytes()[name.len() - end.len()..].eq_ignore_ascii_case(end.as_bytes())
        }
        None => name.eq_ignore_ascii_case(wanted),
    }
}

/// The folders that the index keeps as one entry and does not look into.
#[derive(Clone, Debug, Default)]
pub struct Exclusions {
    user: Rules,
    built_in: Rules,
    /// Built-in rules that the user deleted: no built-in rule may take these.
    keep: Rules,
    cache_tag: bool,
    /// The neighbors that `<beside>` rules ask for, with the folders of the rules.
    signs: HashMap<String, Vec<String>>,
    fingerprint: u64,
}

impl Exclusions {
    /// Builds the matcher from a list. `<home>` comes from `USERPROFILE`.
    pub fn new<S: AsRef<str>>(lines: &[S]) -> Self {
        let home = std::env::var("USERPROFILE").ok();
        Self::with_home(lines, home.as_deref())
    }

    /// Like `new`, with the home folder given. A rule that uses `<home>` is
    /// dropped when `home` is `None`.
    pub fn with_home<S: AsRef<str>>(lines: &[S], home: Option<&str>) -> Self {
        let home = home.and_then(|home| normalize(home, None));
        let home = home.as_deref();
        let listed: BTreeSet<String> =
            lines.iter().filter_map(|line| normalize(line.as_ref(), home)).collect();
        let known: BTreeSet<String> = built_in()
            .filter(|entry| entry.until > LIST_VERSION)
            .filter_map(|entry| normalize(entry.rule, home))
            .collect();

        let mut result = Self::default();
        for line in &listed {
            if line == CACHE_TAG_RULE {
                result.cache_tag = true;
            } else if known.contains(line) {
                result.built_in.add(line, home);
            } else {
                result.user.add(line, home);
            }
        }
        let deleted: Vec<&String> = known.difference(&listed).collect();
        // A `<beside>` rule says nothing about folders without the neighbor.
        for line in deleted.iter().filter(|line| !line.contains(BESIDE)) {
            result.keep.add(line, home);
        }
        result.fingerprint = fingerprint(&listed, &deleted);
        for (folder, places) in result.built_in.0.iter().chain(&result.user.0) {
            for place in places {
                let Place::Beside(names) = place else { continue };
                for name in names {
                    result.signs.entry(name.clone()).or_default().push(folder.clone());
                }
            }
        }
        result
    }

    /// The built-in list alone.
    pub fn default_list(app_data_dir: &Path) -> Self {
        Self::new(&list_of(LIST_VERSION, app_data_dir))
    }

    /// A number for what the rules say. It does not change with the order or
    /// the case of the lines.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Whether any rule is about folders of this lowercase name. When not,
    /// `is_excluded` is false, and the caller needs no path.
    pub fn has_rule_for(&self, name: &str) -> bool {
        self.built_in.0.contains_key(name) || self.user.0.contains_key(name)
    }

    pub fn is_excluded(&self, folder: &Folder<'_>) -> bool {
        self.user.matches(folder) || (self.built_in.matches(folder) && !self.keep.matches(folder))
    }

    /// Whether this folder is left out if it holds a cache tag (`is_cache_tag`).
    pub fn takes_tagged(&self, folder: &Folder<'_>) -> bool {
        self.cache_tag && !self.keep.matches(folder)
    }

    /// The lowercase folder names that rules are about.
    pub fn folder_names(&self) -> impl Iterator<Item = &str> {
        self.built_in.0.keys().chain(self.user.0.keys()).map(String::as_str)
    }

    /// The names of the folders that a new entry `name` (lowercase) can take out
    /// of the index, because a rule waits for a neighbor like it.
    pub fn folders_beside(&self, name: &str) -> impl Iterator<Item = &str> {
        let by_extension = name.rfind('.').and_then(|dot| self.signs.get(&format!("*{}", &name[dot..])));
        self.signs.get(name).into_iter().chain(by_extension).flatten().map(String::as_str)
    }
}

/// True when the file is a real cache tag: the name alone proves nothing.
pub fn is_cache_tag(path: &Path) -> bool {
    let mut start = [0u8; CACHE_TAG_SIGNATURE.len()];
    std::fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut start))
        .is_ok_and(|()| start == CACHE_TAG_SIGNATURE)
}

/// FNV-1a over the lines of the list, then the built-in lines it has not.
fn fingerprint(listed: &BTreeSet<String>, deleted: &[&String]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut add = |byte: u8| {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for line in listed {
        line.bytes().for_each(&mut add);
        add(b'\n');
    }
    add(0);
    for line in deleted {
        line.bytes().for_each(&mut add);
        add(b'\n');
    }
    hash
}

// ---------------------------------------------------------------------------
// The file
// ---------------------------------------------------------------------------

/// The header of list versions 1 and 2 (up to Prism 1.1.0).
const OLD_HEADER: &str = "\
# Prism file index: folders that Prism does not index.
# One item on each line. Blank lines and lines that start with # are ignored.
# A folder name (node_modules) matches a folder of that name anywhere.
# An absolute path (C:\\Work\\cache) matches only that folder.
# <home> stands for your user folder.
# Prism reads this file when it starts. A changed list starts a new full walk.
";

const HEADER: &str = "\
# Prism file index: folders that Prism does not look into.
# A search finds such a folder by its name, but not the files in it. Type its path to list them.
#
# One rule on each line. Blank lines and lines that start with # are ignored.
#   node_modules             a folder of that name, anywhere
#   C:\\Work\\old              only that folder
#   build\\tmp                a folder \"tmp\" in a folder \"build\", anywhere
#   <home>\\work\\**\\out       a folder \"out\" at any depth below that folder
#   target <beside> pom.xml  a folder \"target\" in a folder that also has a pom.xml
#   <cachedir.tag>           a folder that a tool marked as a cache with a CACHEDIR.TAG file
# <home> stands for your user folder.
#
# Prism reads this file when it starts. Add your own lines anywhere. To search in a folder that
# Prism leaves out, delete its line: an update of Prism does not bring it back.
";

/// Says which version of the built-in list the file was offered.
const STAMP: &str = "# prism-defaults: ";

/// The rules of a file: one for each line that is not blank and no comment.
fn parse_lines(text: &str) -> Vec<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// A new file with the built-in list.
fn default_file(app_data_dir: &Path) -> String {
    let mut text = format!("{HEADER}{STAMP}{LIST_VERSION}\n");
    for (title, group) in BUILT_IN {
        text += &format!("\n# {title}\n");
        for entry in group.iter().filter(|entry| entry.until > LIST_VERSION) {
            text += entry.rule;
            text.push('\n');
        }
    }
    text += &format!("\n# The files of Prism itself\n{}\n", app_data_dir.display());
    text
}

/// The version of the built-in list that the file started from. Files up to
/// Prism 1.1.0 do not say it, so the lines have to. `None`: the user replaced
/// the list with their own.
fn offered_version(text: &str, listed: &BTreeSet<String>, home: Option<&str>) -> Option<u32> {
    let stamp = text.lines().find_map(|line| line.trim().strip_prefix(STAMP)?.trim().parse().ok());
    if stamp.is_some() {
        return stamp;
    }
    // How many of the rules that came with a version are in the file.
    let share_of = |version: u32| {
        let rules: Vec<String> = built_in()
            .filter(|entry| entry.since == version)
            .filter_map(|entry| normalize(entry.rule, home))
            .collect();
        rules.iter().filter(|rule| listed.contains(*rule)).count() as f32 / rules.len() as f32
    };
    // A quarter: a user of version 1 can have added a few of the names that
    // version 2 brought, but not a dozen.
    if share_of(2) >= 0.25 {
        Some(2)
    } else if share_of(1) >= 0.5 {
        Some(1)
    } else {
        None
    }
}

/// The text of the file with the built-in rules that are new since it was
/// written, and without the ones that Prism retired. Every other line stays as
/// it is. `None` when the file is up to date.
fn merge_built_in(text: &str, app_data_dir: &Path, home: Option<&str>) -> Option<String> {
    let home = home.and_then(|home| normalize(home, None));
    let form = |line: &str| normalize(line, home.as_deref());
    let forms = |version: u32| -> BTreeSet<String> {
        list_of(version, app_data_dir).iter().filter_map(|rule| form(rule)).collect()
    };
    let listed: BTreeSet<String> = parse_lines(text).iter().filter_map(|line| form(line)).collect();
    let offered = offered_version(text, &listed, home.as_deref());
    if offered.is_some_and(|version| version >= LIST_VERSION) {
        return None;
    }
    let mut added = Vec::new();
    let mut gone = BTreeSet::new();
    if let Some(version) = offered {
        let (before, now) = (forms(version), forms(LIST_VERSION));
        added = list_of(LIST_VERSION, app_data_dir);
        added.retain(|rule| form(rule).is_some_and(|rule| !before.contains(&rule) && !listed.contains(&rule)));
        gone = before.difference(&now).cloned().collect();
    }

    let text = text.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let body = text.strip_prefix(OLD_HEADER).unwrap_or(&text);
    let mut merged = format!("{HEADER}{STAMP}{LIST_VERSION}\n");
    if !body.starts_with('\n') {
        merged.push('\n');
    }
    for line in body.lines() {
        let is_rule = !line.trim_start().starts_with('#');
        if line.trim().starts_with(STAMP) || (is_rule && form(line).is_some_and(|rule| gone.contains(&rule))) {
            continue;
        }
        merged += line;
        merged.push('\n');
    }
    if !added.is_empty() {
        merged += "\n# New with this version of Prism\n";
        for rule in &added {
            merged += rule;
            merged.push('\n');
        }
    }
    Some(merged)
}

/// Reads the rules of the app data folder. The first start writes the file with
/// the built-in list, and a file of an older Prism gets the rules that are new.
/// When the file cannot be read or written, this run uses the list that it
/// would have.
pub fn load(app_data_dir: &Path) -> Exclusions {
    let home = std::env::var("USERPROFILE").ok();
    Exclusions::with_home(&load_lines(app_data_dir, home.as_deref()), home.as_deref())
}

fn load_lines(app_data_dir: &Path, home: Option<&str>) -> Vec<String> {
    let path = app_data_dir.join(EXCLUSIONS_FILE);
    let (text, write) = match std::fs::read_to_string(&path) {
        Ok(text) => match merge_built_in(&text, app_data_dir, home) {
            Some(merged) => (merged, true),
            None => (text, false),
        },
        Err(error) => {
            let missing = error.kind() == std::io::ErrorKind::NotFound;
            if !missing {
                eprintln!("[Prism Catalog] cannot read {}: {error}", path.display());
            }
            (default_file(app_data_dir), missing)
        }
    };
    if write {
        let _ = std::fs::create_dir_all(app_data_dir);
        if let Err(error) = crate::win32::write_atomic_synced(&path, text.as_bytes()) {
            eprintln!("[Prism Catalog] cannot write {}: {error}", path.display());
        }
    }
    parse_lines(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME_DIR: &str = r"C:\Users\Sam";
    const DATA_DIR: &str = r"C:\Users\Sam\AppData\Roaming\app.prism.launcher";

    fn rules<S: AsRef<str>>(lines: &[S]) -> Exclusions {
        Exclusions::with_home(lines, Some(HOME_DIR))
    }

    /// Asks about a folder whose neighbors have these names.
    fn takes_beside(list: &Exclusions, path: &str, neighbors: &[&str]) -> bool {
        let lower = path.to_lowercase();
        let folder = Folder {
            path: &lower,
            name: lower.rsplit('\\').next().unwrap(),
            has_neighbor: &|wanted| neighbors.iter().any(|name| is_neighbor(wanted, name)),
        };
        let taken = list.is_excluded(&folder);
        assert!(!taken || list.has_rule_for(folder.name), "the short cut must not miss a rule");
        taken
    }

    fn takes(list: &Exclusions, path: &str) -> bool {
        takes_beside(list, path, &[])
    }

    fn takes_tagged(list: &Exclusions, path: &str) -> bool {
        let lower = path.to_lowercase();
        list.takes_tagged(&Folder {
            path: &lower,
            name: lower.rsplit('\\').next().unwrap(),
            has_neighbor: &|_| false,
        })
    }

    fn built_in_rules() -> Exclusions {
        rules(&list_of(LIST_VERSION, Path::new(DATA_DIR)))
    }

    fn data_dir(label: &str) -> std::path::PathBuf {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("../../target/tmp/prism-exclusions-test-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- rules ---

    #[test]
    fn a_name_matches_anywhere_in_any_case() {
        let list = rules(&["Node_Modules", ".GIT"]);
        assert!(takes(&list, r"C:\a\b\node_modules"));
        assert!(takes(&list, r"D:\x\.git"));
        assert!(!takes(&list, r"C:\a\node_modules2"));
    }

    #[test]
    fn a_path_matches_only_that_folder() {
        let list = rules(&[r"C:\Windows\WinSxS", "d:/data/cache/", r"\\?\C:\Data\Skip", "  ", ""]);
        assert!(takes(&list, r"c:\windows\winsxs"));
        assert!(takes(&list, r"D:\data\cache"));
        assert!(takes(&list, r"C:\data\skip"));
        assert!(!takes(&list, r"C:\other\winsxs"));
        assert!(!takes(&list, r"C:\windows\winsxs\amd64"));
    }

    #[test]
    fn home_stands_for_the_user_folder_and_is_dropped_without_one() {
        let list = rules(&[r"<home>\.Cargo\registry"]);
        assert!(takes(&list, r"C:\Users\Sam\.cargo\registry"));
        assert!(!takes(&list, r"C:\Users\Kim\.cargo\registry"));
        let none = Exclusions::with_home(&[r"<home>\.cargo\registry"], None);
        assert!(!takes(&none, r"C:\Users\Sam\.cargo\registry"));
    }

    #[test]
    fn a_short_path_matches_the_end_of_a_path() {
        let list = rules(&[r"build\tmp"]);
        assert!(takes(&list, r"C:\work\app\build\tmp"));
        assert!(!takes(&list, r"C:\work\app\rebuild\tmp"));
        assert!(!takes(&list, r"C:\work\app\build\tmp\kept"));
        assert!(!takes(&list, r"C:\work\tmp"));
    }

    #[test]
    fn a_name_below_a_folder_matches_at_any_depth() {
        let list = rules(&[r"<home>\AppData\**\Cache"]);
        assert!(takes(&list, r"C:\Users\Sam\AppData\Local\App\Default\Cache"));
        assert!(takes(&list, r"C:\Users\Sam\AppData\Cache"));
        assert!(!takes(&list, r"C:\Users\Sam\Documents\Cache"));
    }

    #[test]
    fn a_neighbor_rule_needs_the_neighbor() {
        let list = rules(&["target <beside> Cargo.toml | pom.xml", "obj<beside>*.csproj"]);
        assert!(!takes(&list, r"C:\sales\target"));
        assert!(takes_beside(&list, r"C:\work\app\target", &["src", "cargo.TOML"]));
        assert!(takes_beside(&list, r"C:\work\app\target", &["pom.xml"]));
        assert!(takes_beside(&list, r"C:\work\app\obj", &["App.csproj"]));
        assert!(!takes_beside(&list, r"C:\work\app\obj", &[".csproj", "csproj", "a.csproj.user"]));
        assert_eq!(list.folders_beside("cargo.toml").collect::<Vec<_>>(), ["target"]);
        assert_eq!(list.folders_beside("app.csproj").collect::<Vec<_>>(), ["obj"]);
        assert_eq!(list.folders_beside("readme.md").count(), 0);
    }

    #[test]
    fn a_cache_tag_counts_only_with_its_signature() {
        let dir = data_dir("tag");
        let tag = dir.join("CACHEDIR.TAG");
        assert!(!is_cache_tag(&tag));
        std::fs::write(&tag, "Signature: 8a477f597d28d172789f06886806bc55\n# by a tool").unwrap();
        assert!(is_cache_tag(&tag));
        std::fs::write(&tag, "my notes about CACHEDIR.TAG files, longer than a signature").unwrap();
        assert!(!is_cache_tag(&tag));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_folder_that_a_person_made_stays() {
        let list = built_in_rules();
        for path in [
            r"C:\Users\Sam\Documents\target",
            r"C:\Users\Sam\Documents\build",
            r"C:\Users\Sam\Documents\dist",
            r"C:\Users\Sam\Documents\cache",
            r"C:\Users\Sam\Documents\lib",
            r"C:\Users\Sam\Documents\objects",
            r"C:\Users\Sam\Documents\tmp",
            r"C:\Users\Sam\Documents\library",
            r"C:\Users\Sam\source\vendor",
            r"C:\Users\Sam\source\packages",
            r"C:\Users\Sam\source\app\bin",
            r"C:\Users\Sam\AppData\Roaming\Editor\User",
            r"C:\Users\Sam\AppData\Local\Packages",
            r"C:\Users\Sam\.cargo\bin",
        ] {
            assert!(!takes(&list, path), "{path}");
        }
        // The output that a person looks for: the app that they built.
        assert!(!takes(&list, r"C:\work\app\build\outputs"));
        assert!(!takes_beside(&list, r"C:\work\web\dist", &["package.json"]));
    }

    #[test]
    fn the_built_in_list_takes_generated_folders() {
        let list = built_in_rules();
        for path in [
            r"C:\$Recycle.Bin",
            r"C:\Windows\WinSxS",
            DATA_DIR,
            r"C:\work\web\node_modules",
            r"C:\work\py\env\Lib\site-packages",
            r"C:\Users\Sam\AppData\Roaming\Editor\Code Cache",
            r"C:\Users\Sam\AppData\Roaming\Editor\Partitions\a\Service Worker",
            r"C:\work\app\build\intermediates",
            r"D:\sdk\Android\Sdk\platforms",
        ] {
            assert!(takes(&list, path), "{path}");
        }
        assert!(takes_beside(&list, r"C:\work\app\target", &["Cargo.toml"]));
        assert!(takes_beside(&list, r"C:\Python313\Lib", &["python.exe"]));
        assert!(takes_beside(&list, r"C:\repos\app.git\objects", &["HEAD", "refs"]));
        assert!(takes_tagged(&list, r"C:\anywhere\at-all"));
        assert!(!takes_tagged(&rules(&["node_modules"]), r"C:\anywhere\at-all"));
    }

    #[test]
    fn a_built_in_rule_that_the_user_deleted_opens_its_folder() {
        let mut lines = list_of(LIST_VERSION, Path::new(DATA_DIR));
        lines.retain(|line| line != r"<home>\.cargo\registry" && line != ".venv");
        let list = rules(&lines);
        assert!(!takes(&list, r"C:\Users\Sam\.cargo\registry"));
        // Cargo puts a cache tag in there: that rule must not hide it again.
        assert!(!takes_tagged(&list, r"C:\Users\Sam\.cargo\registry"));
        assert!(!takes_tagged(&list, r"C:\work\py\.venv"));
        assert!(takes_tagged(&list, r"C:\work\py\other"));
        // A rule of the user wins over the deleted one.
        lines.push(r"C:\work\py\.venv".into());
        let list = rules(&lines);
        assert!(takes(&list, r"C:\work\py\.venv"));
        assert!(!takes(&list, r"C:\work\js\.venv"));
    }

    #[test]
    fn the_fingerprint_ignores_order_and_case_and_sees_a_change() {
        let a = rules(&["Node_Modules", ".git"]).fingerprint();
        assert_eq!(a, rules(&[".GIT", "node_modules"]).fingerprint());
        assert_ne!(a, rules(&[".git"]).fingerprint());
        assert_ne!(rules(&[".git"]).fingerprint(), rules::<&str>(&[]).fingerprint());
    }

    #[test]
    fn a_built_in_rule_parses_and_is_there_once() {
        let mut seen = BTreeSet::new();
        for entry in built_in() {
            assert_eq!(normalize(entry.rule, Some(HOME)).as_deref(), Some(entry.rule), "in its final form");
            assert!(seen.insert(entry.rule), "{} is there twice", entry.rule);
            assert!((1..=LIST_VERSION).contains(&entry.since) && entry.since < entry.until);
            assert!(parse_rule(entry.rule, Some(HOME)).is_some(), "{}", entry.rule);
        }
    }

    // --- the file ---

    /// A file as Prism 1.0.29 (version 1) or 1.0.36 (version 2) wrote it.
    fn old_file(version: u32) -> String {
        list_of(version, Path::new(DATA_DIR))
            .iter()
            .fold(OLD_HEADER.to_string(), |text, line| text + line + "\n")
    }

    fn merged(text: &str) -> Option<String> {
        merge_built_in(text, Path::new(DATA_DIR), Some(HOME_DIR))
    }

    fn sorted(mut lines: Vec<String>) -> Vec<String> {
        lines.sort();
        lines
    }

    fn has(lines: &[String], wanted: &str) -> bool {
        lines.iter().any(|line| line == wanted)
    }

    #[test]
    fn comments_blank_lines_spaces_and_a_bom_are_ignored() {
        let text = "\u{feff}# header\n\n  .git  \r\n   # indented comment\nnode_modules\n\n";
        assert_eq!(parse_lines(text), vec![".git", "node_modules"]);
        assert!(parse_lines("# only a comment\n").is_empty());
    }

    #[test]
    fn the_first_start_writes_the_built_in_list() {
        let dir = data_dir("first");
        let lines = load_lines(&dir, Some(HOME_DIR));
        assert_eq!(sorted(lines.clone()), sorted(list_of(LIST_VERSION, &dir)));
        let text = std::fs::read_to_string(dir.join(EXCLUSIONS_FILE)).unwrap();
        assert!(text.starts_with("# Prism file index"));
        // The second start reads the same list and leaves the file alone.
        assert_eq!(load_lines(&dir, Some(HOME_DIR)), lines);
        assert_eq!(std::fs::read_to_string(dir.join(EXCLUSIONS_FILE)).unwrap(), text);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_of_an_older_version_gets_the_new_rules() {
        for version in 1..LIST_VERSION {
            let text = merged(&old_file(version)).expect("a new list");
            let lines = parse_lines(&text);
            assert_eq!(sorted(lines), sorted(list_of(LIST_VERSION, Path::new(DATA_DIR))), "version {version}");
            assert!(!text.contains("starts a new full walk"), "the old header is gone");
            assert_eq!(merged(&text), None, "the second start changes nothing");
        }
    }

    #[test]
    fn a_migration_keeps_what_the_user_did() {
        for version in 1..LIST_VERSION {
            let text = old_file(version).replace("node_modules\n", "").replace("<home>\\.nuget\\packages\n", "")
                + "# my folders\nD:\\Private\nrenders\n.tox\n";
            let text = merged(&text.replace('\n', "\r\n")).expect("a new list");
            let lines = parse_lines(&text);
            assert!(!has(&lines, "node_modules") && !has(&lines, r"<home>\.nuget\packages"), "a rule came back");
            assert!(text.contains("# my folders\nD:\\Private\nrenders\n.tox\n"), "the lines keep their place");
            assert_eq!(lines.iter().filter(|line| *line == ".tox").count(), 1);
            assert!(has(&lines, CACHE_TAG_RULE));
            let list = rules(&lines);
            assert!(!takes(&list, r"C:\work\web\node_modules"));
            assert!(takes(&list, r"D:\Private"));
        }
    }

    #[test]
    fn a_few_names_of_version_2_do_not_make_a_version_2_file() {
        let text = old_file(1) + ".venv\n.next\n.turbo\n.mypy_cache\n";
        let lines = parse_lines(&merged(&text).expect("a new list"));
        assert!(has(&lines, ".parcel-cache"), "a rule that this file was never offered");
        // A version 2 file with a third of its rules deleted stays one.
        let deleted: Vec<&str> =
            built_in().filter(|entry| entry.since == 2).map(|entry| entry.rule).take(15).collect();
        let left = parse_lines(&old_file(2)).into_iter().filter(|line| !deleted.contains(&line.as_str()));
        let text = left.fold(String::new(), |text, line| text + &line + "\n");
        let lines = parse_lines(&merged(&text).expect("a new list"));
        assert!(has(&lines, CACHE_TAG_RULE));
        for gone in deleted {
            assert!(!has(&lines, gone), "{gone} came back");
        }
    }

    #[test]
    fn a_retired_rule_goes_only_when_prism_wrote_it() {
        const PACKAGES: &str = r"<home>\appdata\local\packages";
        assert!(has(&parse_lines(&old_file(2)), PACKAGES));
        assert!(!has(&parse_lines(&merged(&old_file(2)).unwrap()), PACKAGES));
        // Version 1 did not have it: the user wrote it.
        let own = old_file(1) + PACKAGES + "\n";
        assert!(has(&parse_lines(&merged(&own).unwrap()), PACKAGES));
    }

    #[test]
    fn a_list_of_the_user_alone_stays_as_it_is() {
        for text in ["# mine\nbuild\n", "# nothing\n", "node_modules\n.git\n"] {
            let new_text = merged(text).expect("the new header");
            assert_eq!(parse_lines(&new_text), parse_lines(text));
            assert_eq!(merged(&new_text), None);
            let list = rules(&parse_lines(&new_text));
            assert!(!takes(&list, r"C:\work\.gradle"));
            assert!(!takes_tagged(&list, r"C:\work\x"));
        }
    }

    #[test]
    fn a_rule_that_is_deleted_after_the_migration_stays_deleted() {
        let text = merged(&old_file(1)).unwrap().replace("\nsite-packages\n", "\n");
        assert_eq!(merged(&text), None);
        assert!(!takes(&rules(&parse_lines(&text)), r"C:\Python\Lib\site-packages"));
        // A later Prism wrote the file: this one leaves it alone.
        assert_eq!(merged(&format!("{STAMP}99\nbuild\n")), None);
    }
}
