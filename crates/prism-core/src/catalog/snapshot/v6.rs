//! Converts a file of format v6 (Prism 1.1.0).
//!
//! After the header (16 bytes) come sections: length (u64), payload, crc32
//! (u32), zeros up to a multiple of 8. The first one has the number of volumes,
//! then each volume has the 16 sections of `Volume` in order, then the trailer.

use std::sync::Arc;

use memmap2::Mmap;

use super::super::store::{build_base, Buf, Source, Symbols, Texts, NONE};
use super::{Cursor, Snapshot, MAX_VOLUMES};

const HEADER_BYTES: usize = 16;
/// High bit of `display`: the other bits are the number of a case variant.
const VARIANT: u32 = 1 << 31;

struct Input<'a> {
    mmap: &'a Arc<Mmap>,
    position: usize,
}

impl<'a> Input<'a> {
    /// Position and length of the next payload, checked with its crc32.
    fn section(&mut self) -> Result<(usize, usize), String> {
        let mut rest = Cursor(self.mmap.get(self.position..).ok_or("the file is truncated")?);
        let length = usize::try_from(rest.u64()?).map_err(|_| "the file is truncated")?;
        let payload = rest.take(length)?;
        if rest.u32()? != crc32fast::hash(payload) {
            return Err("a checksum does not match".into());
        }
        let start = self.position + 8;
        self.position = (start + length + 4).next_multiple_of(8);
        Ok((start, length))
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let (start, length) = self.section()?;
        Ok(&self.mmap[start..start + length])
    }

    fn text(&mut self) -> Result<&'a str, String> {
        std::str::from_utf8(self.bytes()?).map_err(|_| "a text section is not UTF-8".to_string())
    }

    fn u32s(&mut self) -> Result<Buf<u32>, String> {
        let (start, length) = self.section()?;
        Buf::mapped(self.mmap, start, length)
    }

    fn u16s(&mut self) -> Result<Buf<u16>, String> {
        let (start, length) = self.section()?;
        Buf::mapped(self.mmap, start, length)
    }
}

/// Texts one after the other, and where each one ends.
struct Pool<'a> {
    text: &'a str,
    ends: Buf<u32>,
}

impl Pool<'_> {
    fn get(&self, number: usize) -> &str {
        let ends = self.ends.as_slice();
        let start = number.checked_sub(1).map_or(Some(0), |before| ends.get(before).copied());
        let range = start.zip(ends.get(number).copied());
        range.and_then(|(start, end)| self.text.get(start as usize..end as usize)).unwrap_or("")
    }
}

impl Texts for &Pool<'_> {
    fn text(&mut self, name: usize) -> &str {
        self.get(name)
    }
}

struct Volume<'a> {
    root_path: String,
    /// Sorted by (byte length, text).
    names: Pool<'a>,
    /// Exact names that differ from their lowercase name, and that name.
    variants: Pool<'a>,
    variant_names: Buf<u32>,
    parents: Buf<u32>,
    display: Buf<u32>,
    flags: Buf<u16>,
    seqs: Buf<u16>,
    record_keys: Buf<u32>,
    record_entries: Buf<u32>,
}

impl Volume<'_> {
    fn variant_of(&self, entry: usize) -> Option<usize> {
        let display = self.display.get(entry).filter(|&display| display != NONE)?;
        (display & VARIANT != 0).then_some((display & !VARIANT) as usize)
    }
}

impl Source for Volume<'_> {
    fn root_path(&self) -> &str {
        &self.root_path
    }

    fn entries(&self) -> usize {
        self.parents.len()
    }

    fn parent_of(&self, entry: usize) -> u32 {
        self.parents.get(entry).unwrap_or(NONE)
    }

    fn flags_of(&self, entry: usize) -> u16 {
        self.flags.get(entry).unwrap_or(0)
    }

    fn seq_of(&self, entry: usize) -> u16 {
        self.seqs.get(entry).unwrap_or(0)
    }

    fn name_of(&self, entry: usize) -> u32 {
        match self.variant_of(entry) {
            Some(variant) => self.variant_names.get(variant),
            None => self.display.get(entry),
        }
        .unwrap_or(NONE)
    }

    fn push_exact_name(&self, entry: usize, lower: &str, out: &mut String) {
        out.push_str(self.variant_of(entry).map_or(lower, |variant| self.variants.get(variant)));
    }

    fn exact_len(&self, entry: usize) -> usize {
        match self.variant_of(entry) {
            Some(variant) => self.variants.get(variant).len(),
            None => self.names.get(self.name_of(entry) as usize).len(),
        }
    }

    fn sorted_names(&self) -> Vec<u32> {
        (0..self.names.ends.len() as u32).collect()
    }

    fn texts(&self) -> impl Texts + '_ {
        &self.names
    }

    fn records(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.record_keys.as_slice().iter().copied().zip(self.record_entries.as_slice().iter().copied())
    }

    fn new_penalties(&self) -> bool {
        // Those of the file can be old: from before a folder got another name.
        true
    }

    fn symbols(&self) -> Option<(Symbols, u32)> {
        None
    }
}

pub(super) fn convert(mmap: &Arc<Mmap>) -> Result<Snapshot, String> {
    let mut input = Input { mmap, position: HEADER_BYTES };
    let count = Cursor(input.bytes()?).u32()?;
    if count > MAX_VOLUMES {
        return Err("too many volumes in the file index".into());
    }
    let mut volumes = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let meta = Cursor(input.bytes()?).meta()?;
        let _len_offsets = input.section()?;
        let names = Pool { text: input.text()?, ends: input.u32s()? };
        let (_masks, _heads) = (input.section()?, input.section()?);
        let variants = Pool { text: input.text()?, ends: input.u32s()? };
        let variant_names = input.u32s()?;
        let (parents, display) = (input.u32s()?, input.u32s()?);
        let (flags, seqs) = (input.u16s()?, input.u16s()?);
        let _next = input.section()?;
        let (record_keys, record_entries) = (input.u32s()?, input.u32s()?);
        let root_path = meta.mount_path.trim_end_matches('\\').to_string();
        let volume = Volume {
            root_path,
            names,
            variants,
            variant_names,
            parents,
            display,
            flags,
            seqs,
            record_keys,
            record_entries,
        };
        let entries = volume.parents.len();
        if entries == 0 || [volume.display.len(), volume.flags.len(), volume.seqs.len()].iter().any(|&len| len != entries) {
            return Err("the entry arrays differ in length".into());
        }
        let base = build_base(&volume)?;
        // The result is checked, so a wrong v6 file is built again.
        base.verify(meta.root_record)?;
        volumes.push((meta, base));
    }
    if input.bytes()? != b"PRISM-END" || input.position < mmap.len() {
        return Err("the trailer is wrong".into());
    }
    Ok(Snapshot { id: 0, volumes })
}
