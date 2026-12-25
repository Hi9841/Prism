//! Compact read-only arrays of a segment base, owned or in a mapped file.
//!
//! `Buf` is the sole `unsafe` boundary for memory-mapped snapshot arrays. The
//! other types read their numbers straight from its bytes, so a mapped index
//! needs no private memory:
//! - `Packed`: numbers of a fixed bit width.
//! - `Small`: numbers that are nearly all small.
//! - `RankBits`: a bit set that counts the set bits before a position.
//! - `RecordMap`: MFT record number -> entry.
//!
//! The payload of a mapped file is not checked at load. Every read here is
//! bounds-checked and gives a default for a bad position.

use std::marker::PhantomData;
use std::sync::Arc;

use memmap2::Mmap;

/// Number types that a mapped file may hold: every bit pattern is a value.
pub(in super::super) trait Plain: Copy {}
impl Plain for u8 {}
impl Plain for u16 {}
impl Plain for u32 {}
impl Plain for u64 {}

/// Contiguous read-only slice backed either by an owned `Vec<T>` or an aligned
/// region of a memory-mapped snapshot file.
pub(in super::super) enum Buf<T: Plain> {
    Owned(Vec<T>),
    Mapped {
        mmap: Arc<Mmap>,
        offset: usize,
        len: usize,
        _marker: PhantomData<T>,
    },
}

impl<T: Plain> Buf<T> {
    pub(in super::super) fn owned(mut data: Vec<T>) -> Self {
        data.shrink_to_fit();
        Self::Owned(data)
    }

    /// `bytes` bytes of the file from `offset` on.
    pub(in super::super) fn mapped(mmap: &Arc<Mmap>, offset: usize, bytes: usize) -> Result<Self, String> {
        let size = std::mem::size_of::<T>();
        if !bytes.is_multiple_of(size) {
            return Err("a number section has a wrong length".into());
        }
        let end = offset.checked_add(bytes).ok_or("a section overflows")?;
        if end > mmap.len() {
            return Err("a section extends past the file".into());
        }
        if !(mmap.as_ptr() as usize + offset).is_multiple_of(std::mem::align_of::<T>()) {
            return Err("a section is not aligned".into());
        }
        Ok(Self::Mapped { mmap: Arc::clone(mmap), offset, len: bytes / size, _marker: PhantomData })
    }

    #[inline]
    pub(in super::super) fn as_slice(&self) -> &[T] {
        match self {
            Self::Owned(data) => data.as_slice(),
            // SAFETY: `mapped()` verified bounds and alignment, the target is
            // little-endian, and `Plain` types have no invalid bit pattern.
            Self::Mapped { mmap, offset, len, .. } => unsafe {
                std::slice::from_raw_parts(mmap.as_ptr().add(*offset).cast::<T>(), *len)
            },
        }
    }

    /// The bytes as they are in the file.
    pub(in super::super) fn as_bytes(&self) -> &[u8] {
        let data = self.as_slice();
        // SAFETY: plain numbers have no padding, and the target is little-endian.
        unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), std::mem::size_of_val(data)) }
    }

    #[inline]
    pub(in super::super) fn get(&self, index: usize) -> Option<T> {
        self.as_slice().get(index).copied()
    }

    #[inline]
    pub(in super::super) fn len(&self) -> usize {
        match self {
            Self::Owned(data) => data.len(),
            Self::Mapped { len, .. } => *len,
        }
    }

    pub(in super::super) fn is_mapped(&self) -> bool {
        matches!(self, Self::Mapped { .. })
    }
}

// ---------------------------------------------------------------------------
// Packed numbers
// ---------------------------------------------------------------------------

/// Bytes after the last number, so that each read may take 8 bytes.
const PACKED_TAIL: usize = 7;

/// The bits that `max` needs (at least 1).
pub(in super::super) fn width_for(max: u32) -> u32 {
    (32 - max.leading_zeros()).max(1)
}

/// `len` numbers of `width` bits each.
pub(in super::super) struct Packed {
    pub(in super::super) bytes: Buf<u8>,
    width: u32,
    len: usize,
}

impl Packed {
    pub(in super::super) fn new(bytes: Buf<u8>, width: u32, len: usize) -> Result<Self, String> {
        if !(1..=32).contains(&width) || bytes.len() != (len * width as usize).div_ceil(8) + PACKED_TAIL {
            return Err("a packed section has a wrong length".into());
        }
        Ok(Self { bytes, width, len })
    }

    #[inline]
    pub(in super::super) fn get(&self, index: usize) -> Option<u32> {
        if index >= self.len {
            return None;
        }
        let bit = index * self.width as usize;
        let chunk = self.bytes.as_slice().get(bit / 8..)?.first_chunk::<8>()?;
        let mask = (1u64 << self.width) - 1;
        Some((u64::from_le_bytes(*chunk) >> (bit % 8) & mask) as u32)
    }

    pub(in super::super) fn len(&self) -> usize {
        self.len
    }

    pub(in super::super) fn width(&self) -> u32 {
        self.width
    }
}

/// Writes `Packed`. A number that does not fit makes the width grow.
pub(super) struct PackedWriter {
    bytes: Vec<u8>,
    width: u32,
    len: usize,
    pending: u64,
    pending_bits: u32,
}

impl PackedWriter {
    pub(super) fn new(width: u32, capacity: usize) -> Self {
        let bytes = Vec::with_capacity((capacity * width as usize).div_ceil(8) + PACKED_TAIL);
        Self { bytes, width, len: 0, pending: 0, pending_bits: 0 }
    }

    pub(super) fn push(&mut self, value: u32) {
        if self.width < 32 && value >> self.width != 0 {
            self.widen(width_for(value));
        }
        self.pending |= u64::from(value) << self.pending_bits;
        self.pending_bits += self.width;
        self.len += 1;
        while self.pending_bits >= 8 {
            self.bytes.push(self.pending as u8);
            self.pending >>= 8;
            self.pending_bits -= 8;
        }
    }

    fn widen(&mut self, width: u32) {
        let len = self.len;
        let old = std::mem::replace(self, Self::new(width, len + 1)).finish();
        for index in 0..len {
            self.push(old.get(index).unwrap_or(0));
        }
    }

    pub(super) fn finish(mut self) -> Packed {
        if self.pending_bits > 0 {
            self.bytes.push(self.pending as u8);
        }
        self.bytes.extend_from_slice(&[0; PACKED_TAIL]);
        Packed { bytes: Buf::owned(self.bytes), width: self.width, len: self.len }
    }
}

// ---------------------------------------------------------------------------
// Mostly small numbers
// ---------------------------------------------------------------------------

/// A `u16` and the marker for a large number need no more bits.
const MAX_SMALL_WIDTH: u32 = 17;

/// `u16` numbers, most of them small: packed in the width that takes the
/// fewest bytes. The largest number of that width stands for one that does not
/// fit, which is in a sorted list.
pub(in super::super) struct Small {
    pub(in super::super) packed: Packed,
    /// The positions of the large numbers, ascending, and the numbers.
    pub(in super::super) large_at: Buf<u32>,
    pub(in super::super) large: Buf<u16>,
}

impl Small {
    pub(in super::super) fn new(packed: Packed, large_at: Buf<u32>, large: Buf<u16>) -> Result<Self, String> {
        if large_at.len() != large.len() || packed.width > MAX_SMALL_WIDTH {
            return Err("the small numbers are wrong".into());
        }
        Ok(Self { packed, large_at, large })
    }

    pub(super) fn of(numbers: &[u16]) -> Self {
        // For each width: how many numbers need more bits, or are the marker.
        let mut large = [0usize; 18];
        for &number in numbers {
            let fits = 32 - (u32::from(number) + 1).leading_zeros();
            large[..fits as usize].iter_mut().for_each(|count| *count += 1);
        }
        let bytes = |width: u32| (numbers.len() * width as usize).div_ceil(8) + 6 * large[width as usize];
        let width = (1..=MAX_SMALL_WIDTH).min_by_key(|&width| bytes(width)).unwrap_or(MAX_SMALL_WIDTH);
        let marker = (1u32 << width) - 1;
        let mut packed = PackedWriter::new(width, numbers.len());
        let (mut large_at, mut large) = (Vec::new(), Vec::new());
        for (at, &number) in numbers.iter().enumerate() {
            packed.push(u32::from(number).min(marker));
            if u32::from(number) >= marker {
                large_at.push(at as u32);
                large.push(number);
            }
        }
        Self { packed: packed.finish(), large_at: Buf::owned(large_at), large: Buf::owned(large) }
    }

    #[inline]
    pub(in super::super) fn get(&self, index: usize) -> Option<u16> {
        let number = self.packed.get(index)?;
        if number != (1 << self.packed.width) - 1 {
            return Some(number as u16);
        }
        let at = self.large_at.as_slice().binary_search(&(index as u32)).ok()?;
        self.large.get(at)
    }
}

// ---------------------------------------------------------------------------
// Bits with a rank
// ---------------------------------------------------------------------------

/// One block is 8 words (a cache line): a header, then 448 bits.
const BLOCK_WORDS: usize = 8;
const BLOCK_BITS: usize = (BLOCK_WORDS - 1) * 64;

/// `len` bits. The header of a block is the number of set bits before it.
pub(in super::super) struct RankBits {
    pub(in super::super) words: Buf<u64>,
    len: usize,
}

impl RankBits {
    pub(in super::super) fn new(words: Buf<u64>, len: usize) -> Result<Self, String> {
        if words.len() != len.div_ceil(BLOCK_BITS) * BLOCK_WORDS {
            return Err("a bit section has a wrong length".into());
        }
        Ok(Self { words, len })
    }

    #[inline]
    fn block(&self, index: usize) -> Option<&[u64; BLOCK_WORDS]> {
        self.words.as_slice().get(index * BLOCK_WORDS..)?.first_chunk()
    }

    pub(in super::super) fn get(&self, index: usize) -> bool {
        let bit = index % BLOCK_BITS;
        index < self.len
            && self.block(index / BLOCK_BITS).is_some_and(|block| block[1 + bit / 64] >> (bit % 64) & 1 != 0)
    }

    /// The number of set bits before `index`. Never more than `index`.
    #[inline]
    pub(in super::super) fn rank(&self, index: usize) -> usize {
        let index = index.min(self.len);
        let bit = index % BLOCK_BITS;
        let (before, own) = match self.block(index / BLOCK_BITS) {
            Some(block) => {
                let (whole, rest) = (bit / 64, bit % 64);
                let last = block[1 + whole] & ((1 << rest) - 1);
                (block[0], ones(&block[1..1 + whole]) + last.count_ones() as usize)
            }
            // `index` is the length, and the last block is full.
            None => match (self.len / BLOCK_BITS).checked_sub(1).and_then(|last| self.block(last)) {
                Some(last) => (last[0], ones(&last[1..])),
                None => (0, 0),
            },
        };
        (before.min(index as u64) as usize + own).min(index)
    }

    /// The position of the set bit number `nth`, counted from `from` on (0 is
    /// the first set bit at `from` or after it). `None` past the last one.
    pub(in super::super) fn select_from(&self, from: usize, mut nth: usize) -> Option<usize> {
        let (mut index, mut start) = (from / BLOCK_BITS, from % BLOCK_BITS);
        loop {
            let block = self.block(index)?;
            for word in start / 64..BLOCK_WORDS - 1 {
                let mut bits = block[1 + word];
                if word == start / 64 {
                    bits &= u64::MAX << (start % 64);
                }
                let count = bits.count_ones() as usize;
                if nth >= count {
                    nth -= count;
                    continue;
                }
                for _ in 0..nth {
                    bits &= bits - 1;
                }
                let found = index * BLOCK_BITS + word * 64 + bits.trailing_zeros() as usize;
                return (found < self.len).then_some(found);
            }
            (index, start) = (index + 1, 0);
        }
    }

    pub(in super::super) fn len(&self) -> usize {
        self.len
    }
}

fn ones(words: &[u64]) -> usize {
    words.iter().map(|word| word.count_ones() as usize).sum()
}

#[derive(Default)]
pub(super) struct RankBitsWriter {
    words: Vec<u64>,
    len: usize,
    set: usize,
}

impl RankBitsWriter {
    pub(super) fn with_capacity(bits: usize) -> Self {
        Self { words: Vec::with_capacity(bits.div_ceil(BLOCK_BITS) * BLOCK_WORDS), len: 0, set: 0 }
    }

    pub(super) fn push(&mut self, bit: bool) {
        let at = self.len % BLOCK_BITS;
        if at == 0 {
            self.words.push(self.set as u64);
            self.words.resize(self.words.len() + BLOCK_WORDS - 1, 0);
        }
        if bit {
            let word = self.words.len() - (BLOCK_WORDS - 1) + at / 64;
            self.words[word] |= 1 << (at % 64);
            self.set += 1;
        }
        self.len += 1;
    }

    pub(super) fn finish(self) -> RankBits {
        RankBits { words: Buf::owned(self.words), len: self.len }
    }
}

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// MFT record number -> entry. The records in use are a bit set of pages with
/// 448 records each (only pages in use are stored, sorted). The rank of a
/// record is its position in `entries`.
pub(in super::super) struct RecordMap {
    /// Per page: page number (low half) and records before it (high half) in
    /// one word, then 448 bits.
    pub(in super::super) pages: Buf<u64>,
    pub(in super::super) entries: Packed,
}

impl RecordMap {
    pub(in super::super) fn new(pages: Buf<u64>, entries: Packed) -> Result<Self, String> {
        if !pages.len().is_multiple_of(BLOCK_WORDS) {
            return Err("the record pages have a wrong length".into());
        }
        Ok(Self { pages, entries })
    }

    fn page_count(&self) -> usize {
        self.pages.len() / BLOCK_WORDS
    }

    #[inline]
    fn page(&self, index: usize) -> Option<&[u64; BLOCK_WORDS]> {
        self.pages.as_slice().get(index * BLOCK_WORDS..)?.first_chunk()
    }

    fn page_number(&self, index: usize) -> usize {
        self.page(index).map_or(usize::MAX, |page| page[0] as u32 as usize)
    }

    pub(in super::super) fn get(&self, record: u32) -> Option<u32> {
        let wanted = record as usize / BLOCK_BITS;
        // Page numbers grow by at least 1 a page, so `wanted` is at most
        // `gaps` places before the position that it has with no gap.
        let last = self.page_count().checked_sub(1)?;
        let gaps = self.page_number(last).saturating_sub(last);
        let (mut low, mut high) = (wanted.saturating_sub(gaps).min(last), wanted.min(last));
        while low < high {
            let middle = low + (high - low) / 2;
            if self.page_number(middle) < wanted {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let page = self.page(low)?;
        let bit = record as usize % BLOCK_BITS;
        if page[0] as u32 as usize != wanted || page[1 + bit / 64] >> (bit % 64) & 1 == 0 {
            return None;
        }
        let rank = (page[0] >> 32) as usize
            + ones(&page[1..1 + bit / 64])
            + (page[1 + bit / 64] & ((1 << (bit % 64)) - 1)).count_ones() as usize;
        self.entries.get(rank)
    }

    /// Every (record, entry), records ascending.
    pub(in super::super) fn iter(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        (0..self.page_count())
            .filter_map(|index| self.page(index))
            .flat_map(|page| {
                let first = u64::from(page[0] as u32) * BLOCK_BITS as u64;
                (0..BLOCK_BITS).filter(|bit| page[1 + bit / 64] >> (bit % 64) & 1 != 0).map(move |bit| first + bit as u64)
            })
            .enumerate()
            .filter_map(|(rank, record)| Some((u32::try_from(record).ok()?, self.entries.get(rank)?)))
    }
}

pub(super) struct RecordWriter {
    pages: Vec<u64>,
    entries: PackedWriter,
}

impl RecordWriter {
    /// `last_entry`: the largest entry number that comes.
    pub(super) fn new(last_entry: u32, capacity: usize) -> Self {
        Self { pages: Vec::new(), entries: PackedWriter::new(width_for(last_entry), capacity) }
    }

    /// Records have to come in ascending order.
    pub(super) fn push(&mut self, record: u32, entry: u32) {
        let (page, bit) = (record as usize / BLOCK_BITS, record as usize % BLOCK_BITS);
        let open = self.pages.len().checked_sub(BLOCK_WORDS).map(|start| self.pages[start] as u32 as usize);
        if open != Some(page) {
            self.pages.push((self.entries.len as u64) << 32 | page as u64);
            self.pages.resize(self.pages.len() + BLOCK_WORDS - 1, 0);
        }
        let word = self.pages.len() - (BLOCK_WORDS - 1) + bit / 64;
        self.pages[word] |= 1 << (bit % 64);
        self.entries.push(entry);
    }

    pub(super) fn finish(self) -> RecordMap {
        RecordMap { pages: Buf::owned(self.pages), entries: self.entries.finish() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_numbers_round_trip_and_widen() {
        for width in [1, 4, 7, 22, 32] {
            let mut writer = PackedWriter::new(width, 0);
            let mask = (1u64 << width) - 1;
            let value = |index: u64| (index.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 20 & mask) as u32;
            (0..1_000).for_each(|index| writer.push(value(index)));
            let packed = writer.finish();
            assert!((0..1_000).all(|index| packed.get(index as usize) == Some(value(index))));
            assert_eq!((packed.get(1_000), packed.width()), (None, width));
        }
        let mut writer = PackedWriter::new(2, 0);
        [3, 0, 1, 9, 70_000, 2].into_iter().for_each(|value| writer.push(value));
        let packed = writer.finish();
        assert_eq!((0..6).filter_map(|index| packed.get(index)).collect::<Vec<_>>(), [3, 0, 1, 9, 70_000, 2]);
        assert!(Packed::new(Buf::owned(vec![0; 8]), 4, 9).is_err());
    }

    #[test]
    fn small_numbers_are_exact_whatever_their_size() {
        for limit in [1u32, 2, 15, 16, 17, 255, 256, 4_000, 65_536] {
            for rare in [2u32, 40, 5_000] {
                let number = |at: u32| {
                    let any = (at.wrapping_mul(0x9e37_79b9) >> 7) % limit;
                    if at % rare == 1 { u16::MAX - any as u16 } else { any as u16 }
                };
                let numbers: Vec<u16> = (0..5_000).map(number).collect();
                let small = Small::of(&numbers);
                assert!((0..5_000).all(|at| small.get(at) == Some(numbers[at])), "{limit} {rare}");
                assert_eq!(small.get(5_000), None);
                let bytes = small.packed.bytes.len() + 6 * small.large.len();
                assert!(bytes <= 17 * numbers.len() / 8 + 8, "about as many as plain numbers at worst");
            }
        }
    }

    #[test]
    fn rank_and_select_agree_with_a_plain_count() {
        for len in [0usize, 1, 447, 448, 449, 896, 5_000] {
            let bit = |index: usize| index % 7 == 3 || (1_000..1_900).contains(&index);
            let mut writer = RankBitsWriter::default();
            (0..len).for_each(|index| writer.push(bit(index)));
            let bits = writer.finish();
            let set: Vec<usize> = (0..len).filter(|&index| bit(index)).collect();
            for index in 0..=len + 1 {
                assert_eq!(bits.rank(index), set.iter().filter(|&&at| at < index).count(), "rank {index} of {len}");
                assert_eq!(bits.get(index), index < len && bit(index));
            }
            for from in (0..len).step_by(61) {
                let after: Vec<usize> = set.iter().copied().filter(|&at| at >= from).collect();
                for nth in [0, 1, 5, after.len().saturating_sub(1), after.len()] {
                    assert_eq!(bits.select_from(from, nth), after.get(nth).copied(), "select {nth} from {from}");
                }
            }
        }
    }

    #[test]
    fn records_map_to_entries_with_gaps_between_pages() {
        let records: Vec<u32> = (0..3_000).filter(|r| r % 3 != 1).chain([50_000_000, 50_000_001, (1 << 27) - 1]).collect();
        let mut writer = RecordWriter::new(records.len() as u32, 0);
        records.iter().enumerate().for_each(|(entry, &record)| writer.push(record, entry as u32));
        let map = writer.finish();
        let held: std::collections::HashMap<u32, u32> = map.iter().collect();
        assert_eq!(held.len(), records.len());
        for record in (0..4_000).chain([49_999_999, 50_000_000, 50_000_001, 50_000_002, (1 << 27) - 1, u32::MAX]) {
            let wanted = records.iter().position(|&held| held == record).map(|entry| entry as u32);
            assert_eq!(map.get(record), wanted, "record {record}");
            assert_eq!(held.get(&record).copied(), wanted);
        }
        assert!(map.pages.len() < 11 * BLOCK_WORDS);
        assert_eq!(RecordWriter::new(0, 0).finish().get(7), None);
    }
}
