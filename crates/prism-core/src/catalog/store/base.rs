//! The immutable part of a segment, and the one way to build it.
//!
//! Entries are numbered by name: the entries of one name are a range, ordered
//! as a search ranks them (score, then place, then age). So an entry stores no
//! name, and a name stores no list. Entry 0 is the volume root, with no name.

use super::buf::{width_for, Buf, Packed, PackedWriter, Plain, RankBits, RankBitsWriter, RecordMap, RecordWriter, Small};
use super::exact::{ExactNames, ExactWriter};
use super::filter::NameFilter;
use super::names::{by_len, sample, NamePool, NameReader, NameWriter, Symbols};
use super::{
    FLAG_DEAD, FLAG_DIRECTORY, FLAG_EXCLUDED, FLAG_PENALTY_MASK, FLAG_ROOT, MAX_DEPTH, MAX_RECORD, NONE,
    PENALTY_STEP, ROOT_ENTRY,
};
use crate::catalog::search::{
    file_name_penalty, folder_penalty_hint, path_depth, path_penalty, FolderPenalty, DIRECTORY_BONUS,
};

/// The first entry of each name with this step is stored.
pub(in super::super) const FIRST_ENTRY_STEP: usize = 64;
/// Bits of a `kinds` number at first. They grow when there are more kinds.
const KIND_BITS: u32 = 4;
/// Different flag values that a segment can hold. A real one has about 20.
pub(in super::super) const MAX_KINDS: usize = 256;

/// The arrays of a segment, mapped from a snapshot or owned.
pub(in super::super) struct Base {
    pub(in super::super) names: NamePool,
    /// What a search reads before the names (`NameFilter`).
    pub(in super::super) filter: Buf<u64>,
    pub(in super::super) exact: ExactNames,
    /// One bit per entry: it is the first one of its name.
    pub(in super::super) starts: RankBits,
    pub(in super::super) first_entries: Buf<u32>,
    pub(in super::super) parents: Packed,
    /// Per entry: a position in `flags`.
    pub(in super::super) kinds: Packed,
    pub(in super::super) flags: Vec<u16>,
    /// The sequence numbers of the file ids.
    pub(in super::super) seqs: Small,
    pub(in super::super) records: RecordMap,
    /// The stored checksum of each mapped section, in file order. Empty for
    /// arrays in private memory.
    pub(in super::super) crcs: Vec<u32>,
}

impl Base {
    /// Checks what can be checked without reading a payload page. The reads
    /// below stay in bounds without it; this finds a wrong file early.
    pub(in super::super) fn check(&self) -> Result<(), String> {
        self.names.check()?;
        let (entries, names) = (self.entries(), self.names.count);
        if entries == 0 || entries >= NONE as usize {
            return Err("the number of entries is wrong".into());
        }
        if [self.starts.len(), self.kinds.len(), self.seqs.packed.len()].iter().any(|&len| len != entries) {
            return Err("the entry sections differ in length".into());
        }
        if !NameFilter::fits(self.filter.as_slice(), names)
            || self.exact.cased.len() != names
            || self.first_entries.len() != names.div_ceil(FIRST_ENTRY_STEP)
        {
            return Err("the name sections differ in length".into());
        }
        if self.flags.is_empty() || self.flags.len() > MAX_KINDS {
            return Err("the flag table is wrong".into());
        }
        Ok(())
    }

    /// Reads every page and checks how the parts belong together.
    pub(in super::super) fn verify(&self, root_record: u64) -> Result<(), String> {
        let entries = self.entries();
        let mut reader = NameReader::new(&self.names, None);
        let mut before = String::new();
        let mut next_entry = 1;
        for name in 0..self.names.count {
            let text = reader.text(name);
            if text.is_empty() || (name > 0 && by_len(&before, text).is_ge()) {
                return Err("the names are not in order".into());
            }
            before.clear();
            before.push_str(text);
            let range = self.entries_of(name);
            if range.start != next_entry || range.is_empty() {
                return Err("the entries of a name are wrong".into());
            }
            next_entry = range.end;
        }
        if next_entry != entries {
            return Err("an entry has no name".into());
        }
        let known = |number: Option<u32>, limit: usize| number.is_some_and(|number| (number as usize) < limit);
        for entry in 0..entries {
            if !known(self.kinds.get(entry), self.flags.len()) || !known(self.parents.get(entry), entries) {
                return Err("an entry is wrong".into());
            }
            if self.seqs.get(entry).is_none() {
                return Err("a sequence number is missing".into());
            }
            if (self.flags_of(entry) & FLAG_ROOT != 0) != (entry == 0) {
                return Err("the root entry is wrong".into());
            }
        }
        let mut last = None;
        for (record, entry) in self.records.iter() {
            if last.is_some_and(|last| last >= record) || entry as usize >= entries {
                return Err("the records are wrong".into());
            }
            last = Some(record);
        }
        if root_record < MAX_RECORD && self.records.get(root_record as u32) != Some(ROOT_ENTRY) {
            return Err("the root record does not point to the root entry".into());
        }
        Ok(())
    }

    #[inline]
    pub(super) fn entries(&self) -> usize {
        self.parents.len()
    }

    /// The name of an entry; `NONE` for the root.
    #[inline]
    pub(super) fn name_of(&self, entry: usize) -> u32 {
        self.starts.rank(entry + 1).checked_sub(1).map_or(NONE, |name| name as u32)
    }

    /// The entries of a name, best place first.
    #[inline]
    pub(super) fn entries_of(&self, name: usize) -> std::ops::Range<usize> {
        let first = self.first_entries.get(name / FIRST_ENTRY_STEP);
        match first.and_then(|first| self.starts.select_from(first as usize, name % FIRST_ENTRY_STEP)) {
            Some(start) => start..self.starts.select_from(start + 1, 0).unwrap_or(self.entries()),
            None => 0..0,
        }
    }

    #[inline]
    pub(super) fn parent_of(&self, entry: usize) -> u32 {
        if entry == ROOT_ENTRY as usize {
            return NONE;
        }
        self.parents.get(entry).unwrap_or(NONE)
    }

    #[inline]
    pub(super) fn flags_of(&self, entry: usize) -> u16 {
        let kind = self.kinds.get(entry).unwrap_or(NONE);
        self.flags.get(kind as usize).copied().unwrap_or(FLAG_DEAD)
    }

    #[inline]
    pub(super) fn seq_of(&self, entry: usize) -> u16 {
        self.seqs.get(entry).unwrap_or(0)
    }

    /// Bytes of the arrays in private memory, and in the mapped file.
    pub(super) fn bytes(&self) -> (usize, usize) {
        fn of<T: Plain>(buf: &Buf<T>) -> (usize, bool) {
            (buf.as_bytes().len(), buf.is_mapped())
        }
        let sizes = [
            of(&self.names.blocks),
            of(&self.names.data),
            of(&self.names.long_lens),
            of(&self.filter),
            of(&self.exact.cased.words),
            of(&self.exact.capitals),
            of(&self.exact.odd_names),
            of(&self.exact.odd_offsets),
            of(&self.exact.odd_data),
            of(&self.starts.words),
            of(&self.first_entries),
            of(&self.parents.bytes),
            of(&self.kinds.bytes),
            of(&self.seqs.packed.bytes),
            of(&self.seqs.large_at),
            of(&self.seqs.large),
            of(&self.records.pages),
            of(&self.records.entries.bytes),
        ];
        let total = |mapped: bool| sizes.iter().filter(|size| size.1 == mapped).map(|size| size.0).sum();
        (total(false), total(true))
    }
}

// ---------------------------------------------------------------------------
// Building
// ---------------------------------------------------------------------------

/// Reads name texts.
pub(in super::super) trait Texts {
    fn text(&mut self, name: usize) -> &str;
}

/// Entries that become a base. Entry 0 is the root. An entry that is dead, or
/// has no live parent folder, is left out.
pub(in super::super) trait Source {
    /// The mount path without the backslash at its end.
    fn root_path(&self) -> &str;
    fn entries(&self) -> usize;
    fn parent_of(&self, entry: usize) -> u32;
    fn flags_of(&self, entry: usize) -> u16;
    fn seq_of(&self, entry: usize) -> u16;
    /// The lowercase name of an entry other than the root.
    fn name_of(&self, entry: usize) -> u32;
    fn push_exact_name(&self, entry: usize, lower: &str, out: &mut String);
    fn exact_len(&self, entry: usize) -> usize;
    /// Every name number, by (byte length, text).
    fn sorted_names(&self) -> Vec<u32>;
    fn texts(&self) -> impl Texts + '_;
    /// (record, entry), records ascending.
    fn records(&self) -> impl Iterator<Item = (u32, u32)> + '_;
    /// Compute the location penalties again. If not, the flags have them.
    fn new_penalties(&self) -> bool;
    /// A symbol table that fits the names, and how many names it was made for.
    fn symbols(&self) -> Option<(Symbols, u32)>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Unknown,
    /// On the way up from a folder below it. To meet it again is a loop.
    OnTheWay,
    /// Live, with live folders above it: entries can be in it.
    Open,
    Closed,
}

/// What the entries of a folder need to know about it.
#[derive(Clone, Copy)]
struct Folder {
    depth: u16,
    path_len: u16,
    /// The location penalty of what is in it, in steps.
    below: u8,
    state: State,
}

struct Folders {
    /// One bit per entry: it is a folder. Its rank is its position in `known`.
    is_folder: RankBits,
    known: Vec<Folder>,
}

impl Folders {
    fn get(&self, entry: usize) -> Option<Folder> {
        if !self.is_folder.get(entry) {
            return None;
        }
        self.known.get(self.is_folder.rank(entry)).copied()
    }

    /// The folder `entry`, if entries can be in it.
    fn open(&self, entry: u32) -> Option<Folder> {
        self.get(entry as usize).filter(|folder| folder.state == State::Open)
    }

    fn of(source: &impl Source) -> Self {
        let entries = source.entries();
        let mut is_folder = RankBitsWriter::with_capacity(entries);
        let mut count = 0;
        for entry in 0..entries {
            let folder = source.flags_of(entry) & (FLAG_DIRECTORY | FLAG_ROOT) != 0;
            is_folder.push(folder);
            count += usize::from(folder);
        }
        let unknown = Folder { depth: 0, path_len: 0, below: 0, state: State::Unknown };
        let mut folders = Self { is_folder: is_folder.finish(), known: vec![unknown; count] };
        let root = source.root_path();
        if let Some(first) = folders.known.first_mut() {
            *first = Folder {
                depth: path_depth(root).min(0xffff) as u16,
                path_len: root.len().min(0xffff) as u16,
                below: penalty_steps(&format!("{root}\\")),
                state: State::Open,
            };
        }
        let new_penalties = source.new_penalties();
        let mut texts = source.texts();
        let mut stack = Vec::new();
        for start in (1..entries).filter(|&entry| source.flags_of(entry) & FLAG_DIRECTORY != 0) {
            // Up to a folder that is known, then down again.
            stack.clear();
            let mut current = start;
            let mut above = loop {
                match folders.get(current) {
                    Some(folder) if folder.state == State::Unknown => {}
                    folder => break folder.filter(|folder| folder.state == State::Open),
                }
                let position = folders.is_folder.rank(current);
                folders.known[position].state = State::OnTheWay;
                stack.push(current);
                current = source.parent_of(current) as usize;
            };
            while let Some(entry) = stack.pop() {
                let flags = source.flags_of(entry);
                // Path building and `chain_alive` go up `MAX_DEPTH` steps at most.
                let open = |parent: &Folder| {
                    flags & (FLAG_DEAD | FLAG_EXCLUDED) == 0 && usize::from(parent.depth) + 1 < MAX_DEPTH
                };
                above = above.filter(open).map(|parent| Folder {
                    depth: parent.depth.saturating_add(1),
                    path_len: longer(parent.path_len, source.exact_len(entry)),
                    below: if new_penalties {
                        below(source, entry, texts.text(source.name_of(entry) as usize), parent.below)
                    } else {
                        0
                    },
                    state: State::Open,
                });
                let position = folders.is_folder.rank(entry);
                folders.known[position] = above.unwrap_or(Folder { state: State::Closed, ..unknown });
            }
        }
        folders
    }
}

/// The length of a path with one more name.
fn longer(path_len: u16, name_len: usize) -> u16 {
    path_len.saturating_add((1 + name_len).min(0xffff) as u16)
}

fn penalty_steps(folder_path: &str) -> u8 {
    (path_penalty(folder_path, "") / PENALTY_STEP) as u8
}

/// The penalty steps of what is in the folder `entry`.
fn below(source: &impl Source, entry: usize, lower: &str, parent_below: u8) -> u8 {
    match folder_penalty_hint(lower, i32::from(parent_below) * PENALTY_STEP) {
        FolderPenalty::Unchanged => parent_below,
        FolderPenalty::Exact(value) => (value / PENALTY_STEP) as u8,
        FolderPenalty::NeedFullPath => {
            let mut chain = Vec::new();
            let mut current = entry;
            while source.flags_of(current) & FLAG_ROOT == 0 && chain.len() < MAX_DEPTH {
                chain.push(current);
                current = source.parent_of(current) as usize;
            }
            let mut path = source.root_path().to_owned();
            let mut texts = source.texts();
            for &entry in chain.iter().rev() {
                path.push('\\');
                source.push_exact_name(entry, texts.text(source.name_of(entry) as usize), &mut path);
            }
            path.push('\\');
            penalty_steps(&path)
        }
    }
}

/// Builds the base of all live entries of `source`. Fails for a source that is
/// a damaged file: a new file must not hide the damage.
pub(in super::super) fn build_base(source: &impl Source) -> Result<Base, String> {
    let entries = source.entries();
    let folders = Folders::of(source);
    let names = source.sorted_names();
    let mut texts = source.texts();
    let new_penalties = source.new_penalties();
    // The flags that an entry gets and the folder it is in, if it stays.
    let kept_as = |entry: usize, lower: &str| -> Option<(u16, Folder)> {
        let flags = source.flags_of(entry);
        let folder = folders.open(source.parent_of(entry)).filter(|_| flags & (FLAG_DEAD | FLAG_ROOT) == 0)?;
        if !new_penalties {
            return Some((flags, folder));
        }
        let steps = folder.below.max((file_name_penalty(lower) / PENALTY_STEP) as u8);
        Some((flags & !FLAG_PENALTY_MASK | u16::from(steps), folder))
    };

    // Group the entries by name: `order` has the old numbers in the new order.
    let mut ends = vec![0u32; names.iter().max().map_or(0, |&name| name as usize + 1)];
    for entry in 1..entries {
        if let Some(count) = ends.get_mut(source.name_of(entry) as usize) {
            *count += 1;
        }
    }
    let mut total = 0;
    for &name in &names {
        total += std::mem::replace(&mut ends[name as usize], total);
    }
    let mut order = vec![NONE; total as usize];
    for entry in 1..entries {
        if let Some(end) = ends.get_mut(source.name_of(entry) as usize) {
            order[*end as usize] = entry as u32;
            *end += 1;
        }
    }

    // Order each group, and number the entries that stay.
    let mut new_number = vec![NONE; entries];
    new_number[0] = ROOT_ENTRY;
    let mut kept = 1u32;
    let mut start = 0;
    let mut ranked: Vec<(i32, u32, u32)> = Vec::new();
    for &name in &names {
        let group = &mut order[start..ends[name as usize] as usize];
        start += group.len();
        let lower = texts.text(name as usize);
        ranked.clear();
        for &entry in group.iter() {
            let Some((flags, folder)) = kept_as(entry as usize, lower) else { continue };
            let bonus = if flags & FLAG_DIRECTORY != 0 { DIRECTORY_BONUS } else { 0 };
            let path_len = longer(folder.path_len, source.exact_len(entry as usize));
            let places = u32::from(folder.depth.saturating_add(1)) << 16 | u32::from(path_len);
            ranked.push((i32::from(flags & FLAG_PENALTY_MASK) * PENALTY_STEP - bonus, places, entry));
        }
        ranked.sort_unstable();
        group.fill(NONE);
        for (slot, &(.., entry)) in group.iter_mut().zip(&ranked) {
            *slot = entry;
            new_number[entry as usize] = kept;
            kept += 1;
        }
    }

    let (symbols, trained_on) = source.symbols().unwrap_or_else(|| {
        let texts: Vec<String> = sample(names.len()).map(|at| texts.text(names[at] as usize).to_owned()).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).collect();
        (Symbols::train(&texts), names.len() as u32)
    });
    let mut writer = BaseWriter::new(&symbols, trained_on, kept as usize);
    let mut exact = String::new();
    let mut start = 0;
    for &name in &names {
        let group = &order[start..ends[name as usize] as usize];
        start += group.len();
        if group.first().is_none_or(|&entry| entry == NONE) {
            continue;
        }
        let lower = texts.text(name as usize);
        writer.start_name(lower);
        for &entry in group.iter().take_while(|&&entry| entry != NONE) {
            let entry = entry as usize;
            let Some((flags, _)) = kept_as(entry, lower) else { continue };
            exact.clear();
            source.push_exact_name(entry, lower, &mut exact);
            writer.entry(&exact, new_number[source.parent_of(entry) as usize], flags, source.seq_of(entry));
        }
        writer.end_name();
    }
    drop((order, ends));

    let mut records = RecordWriter::new(kept - 1, kept as usize);
    for (record, entry) in source.records() {
        if let Some(&entry) = new_number.get(entry as usize).filter(|&&entry| entry != NONE) {
            records.push(record, entry);
        }
    }
    writer.finish(records.finish())
}

struct BaseWriter<'a> {
    names: NameWriter<'a>,
    exact: ExactWriter,
    starts: RankBitsWriter,
    first_entries: Vec<u32>,
    parents: PackedWriter,
    kinds: PackedWriter,
    flags: Vec<u16>,
    seqs: Vec<u16>,
    entries: usize,
    /// The next entry is the first one of its name.
    first: bool,
}

impl<'a> BaseWriter<'a> {
    fn new(symbols: &'a Symbols, trained_on: u32, entries: usize) -> Self {
        let mut writer = Self {
            names: NameWriter::new(symbols, trained_on),
            exact: ExactWriter::default(),
            starts: RankBitsWriter::with_capacity(entries),
            first_entries: Vec::new(),
            parents: PackedWriter::new(width_for(entries as u32 - 1), entries),
            kinds: PackedWriter::new(KIND_BITS, entries),
            flags: Vec::new(),
            seqs: Vec::with_capacity(entries),
            entries: 0,
            first: false,
        };
        writer.push(ROOT_ENTRY, FLAG_ROOT | FLAG_DIRECTORY, 0);
        writer
    }

    fn push(&mut self, parent: u32, flags: u16, seq: u16) {
        let kind = self.flags.iter().position(|&held| held == flags).unwrap_or_else(|| {
            if self.flags.len() < MAX_KINDS {
                self.flags.push(flags);
            }
            self.flags.len() - 1
        });
        self.starts.push(std::mem::take(&mut self.first));
        self.parents.push(parent);
        self.kinds.push(kind as u32);
        self.seqs.push(seq);
        self.entries += 1;
    }

    fn start_name(&mut self, lower: &str) {
        if self.names.count().is_multiple_of(FIRST_ENTRY_STEP) {
            self.first_entries.push(self.entries as u32);
        }
        self.names.push(lower);
        self.exact.start(lower);
        self.first = true;
    }

    fn entry(&mut self, exact: &str, parent: u32, flags: u16, seq: u16) {
        self.exact.entry(exact);
        self.push(parent, flags, seq);
    }

    fn end_name(&mut self) {
        self.exact.end();
    }

    fn finish(self, records: RecordMap) -> Result<Base, String> {
        let names = self.names.finish()?;
        let exact = self.exact.finish(&names)?;
        let mut filter = NameFilter::builder(names.count);
        let mut reader = NameReader::new(&names, None);
        (0..names.count).for_each(|name| filter.push(reader.text(name)));
        let filter = filter.finish();
        Ok(Base {
            names,
            filter: Buf::owned(filter),
            exact,
            starts: self.starts.finish(),
            first_entries: Buf::owned(self.first_entries),
            parents: self.parents.finish(),
            kinds: self.kinds.finish(),
            flags: self.flags,
            seqs: Small::of(&self.seqs),
            records,
            crcs: Vec::new(),
        })
    }
}
