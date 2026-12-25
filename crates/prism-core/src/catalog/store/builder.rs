//! Collects the entries of a volume walk and makes a base of them.

use std::cmp::Ordering;
use std::collections::HashMap;

use super::base::{build_base, Base, Source, Texts};
use super::delta::{IdMap, TextPool, LOWERCASE};
use super::names::{by_len, Symbols};
use super::{
    lowercase, FsNode, VolumeMeta, FLAG_DIRECTORY, FLAG_EXCLUDED, FLAG_ROOT, MAX_NAME_BYTES, MAX_RECORD, NONE,
    ROOT_ENTRY,
};

struct Walked {
    parent: u32,
    name: u32,
    /// A number in `Builder::exact`, or `LOWERCASE`.
    exact: u32,
    flags: u16,
    seq: u16,
}

struct Builder {
    root_path: String,
    root_record: u64,
    names: TextPool,
    exact: TextPool,
    entries: Vec<Walked>,
    records: IdMap<u32>,
}

impl Builder {
    fn new(meta: &VolumeMeta) -> Self {
        let root = Walked { parent: NONE, name: NONE, exact: LOWERCASE, flags: FLAG_ROOT | FLAG_DIRECTORY, seq: 0 };
        let mut records = IdMap::default();
        if meta.root_record < MAX_RECORD {
            records.insert(meta.root_record as u32, ROOT_ENTRY);
        }
        Self {
            root_path: meta.mount_path.trim_end_matches('\\').to_string(),
            root_record: meta.root_record,
            names: TextPool::default(),
            exact: TextPool::default(),
            entries: vec![root],
            records,
        }
    }

    fn entry_of(&self, record: u64) -> Option<u32> {
        self.records.get(&u32::try_from(record).ok()?).copied()
    }

    /// Adds an entry whose parent folder is known.
    fn push(&mut self, node: &FsNode, parent: u32) -> Option<()> {
        let index = u32::try_from(self.entries.len()).ok().filter(|&index| index != NONE)?;
        let lower = lowercase(&node.name);
        if lower.is_empty() || lower.len() > MAX_NAME_BYTES {
            return None;
        }
        let name = self.names.intern(&lower)?;
        let exact = if *lower == node.name { LOWERCASE } else { self.exact.intern(&node.name)? };
        self.entries.push(Walked { parent, name, exact, flags: node.kind_flags(), seq: node.seq });
        self.records.insert(node.record as u32, index);
        Some(())
    }
}

/// A base of `batches`. A child can come before its folder. Entries whose
/// folder never comes are left out, and so are repeats of a record.
pub(super) fn build(meta: &VolumeMeta, batches: impl IntoIterator<Item = Vec<FsNode>>) -> Base {
    let mut builder = Builder::new(meta);
    let mut waiting: HashMap<u64, Vec<FsNode>> = HashMap::new();
    let mut ready = Vec::new();
    for incoming in batches.into_iter().flatten() {
        ready.push(incoming);
        while let Some(node) = ready.pop() {
            if node.record >= MAX_RECORD
                || node.record == builder.root_record
                || builder.entry_of(node.record).is_some()
            {
                continue;
            }
            let Some(parent) = builder.entry_of(node.parent_record) else {
                waiting.entry(node.parent_record).or_default().push(node);
                continue;
            };
            let parent_flags = builder.entries[parent as usize].flags;
            if parent_flags & (FLAG_DIRECTORY | FLAG_EXCLUDED) != FLAG_DIRECTORY
                || builder.push(&node, parent).is_none()
            {
                continue;
            }
            if node.is_dir {
                ready.extend(waiting.remove(&node.record).unwrap_or_default());
            }
        }
    }
    drop(waiting);
    build_base(&builder).expect("the names of a walk are sorted")
}

impl Texts for &TextPool {
    fn text(&mut self, name: usize) -> &str {
        self.get(name)
    }
}

impl Source for Builder {
    fn root_path(&self) -> &str {
        &self.root_path
    }

    fn entries(&self) -> usize {
        self.entries.len()
    }

    fn parent_of(&self, entry: usize) -> u32 {
        self.entries.get(entry).map_or(NONE, |entry| entry.parent)
    }

    fn flags_of(&self, entry: usize) -> u16 {
        self.entries[entry].flags
    }

    fn seq_of(&self, entry: usize) -> u16 {
        self.entries[entry].seq
    }

    fn name_of(&self, entry: usize) -> u32 {
        self.entries[entry].name
    }

    fn push_exact_name(&self, entry: usize, lower: &str, out: &mut String) {
        out.push_str(match self.entries[entry].exact {
            LOWERCASE => lower,
            exact => self.exact.get(exact as usize),
        });
    }

    fn exact_len(&self, entry: usize) -> usize {
        match &self.entries[entry] {
            Walked { exact: LOWERCASE, name, .. } => self.names.get(*name as usize).len(),
            Walked { exact, .. } => self.exact.get(*exact as usize).len(),
        }
    }

    fn sorted_names(&self) -> Vec<u32> {
        let mut order: Vec<u32> = (0..self.names.len() as u32).collect();
        sort_in_parts(&mut order, |&a, &b| by_len(self.names.get(a as usize), self.names.get(b as usize)));
        order
    }

    fn texts(&self) -> impl Texts + '_ {
        &self.names
    }

    fn records(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        let mut records: Vec<(u32, u32)> = self.records.iter().map(|(&record, &entry)| (record, entry)).collect();
        sort_in_parts(&mut records, Ord::cmp);
        records.into_iter()
    }

    fn new_penalties(&self) -> bool {
        true
    }

    fn symbols(&self) -> Option<(Symbols, u32)> {
        None
    }
}

/// Sorts with a few threads: each one sorts a part, and the stable sort then
/// merges the parts, which it finds as sorted runs.
fn sort_in_parts<T: Send>(items: &mut [T], compare: impl Fn(&T, &T) -> Ordering + Sync) {
    const THREADS: usize = 8;
    const MIN_PART: usize = 1 << 15;
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(THREADS);
    let part = items.len().div_ceil(threads).max(MIN_PART);
    if items.len() > part {
        std::thread::scope(|scope| {
            for part in items.chunks_mut(part) {
                scope.spawn(|| part.sort_unstable_by(&compare));
            }
        });
    }
    items.sort_by(compare);
}
