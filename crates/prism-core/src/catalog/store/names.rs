//! The lowercase names of a base, compressed and sorted by (byte length, text).
//!
//! Blocks of 16 names. A block starts with a skip table: for each name the
//! bytes it shares with the name before it, and the length of its code. Then
//! come the codes. A code byte is one of:
//! - a character that file names use often: itself;
//! - a symbol: up to 8 bytes of text, from a table that is trained on the names;
//! - `RAW`: the next byte as it is;
//! - `HEX` (with a count) or a `HEX_RUNS` code: hex digits, two in each byte.
//!   Half of all name text on a developer's PC is hashes.
//!
//! The length of a name follows from its number: `len_offsets` holds the first
//! name of each length. Only names of 256 bytes and more store their length.
//!
//! Reading never trusts the data: a corrupt block gives the name "".

use std::cmp::Ordering;
use std::collections::HashMap;
use std::ops::Range;

use super::base::Texts;
use super::buf::Buf;
use super::delta::TextPool;
use super::{LEN_BUCKETS, MAX_NAME_BYTES};

pub(in super::super) const BLOCK_NAMES: usize = 16;
/// The skip table: shared bytes and code length of each name.
const SKIP_BYTES: usize = BLOCK_NAMES * 2;
/// A code of 255 bytes and more has its length in its first two bytes.
const LONG_CODE: u8 = u8::MAX;

const RAW: u8 = 0;
const HEX: u8 = 1;
/// The codes for the most common lengths of a hex run.
const HEX_RUNS: Range<usize> = 2..8;
/// Shorter runs of hex digits are left to the symbols.
const MIN_HEX_RUN: usize = 8;
const MAX_SYMBOL: usize = 8;
const TRAIN_NAMES: usize = 12_000;
const TRAIN_ROUNDS: usize = 6;
/// Bytes of a stored symbol table.
pub(in super::super) const SYMBOL_BYTES: usize = 256 * 9 + HEX_RUNS.end - HEX_RUNS.start;

/// Characters that stand for themselves. The other byte values cannot occur in
/// a lowercase ASCII file name, so they are free for symbols.
fn is_plain(byte: u8) -> bool {
    matches!(byte, b' '..=b'~') && !byte.is_ascii_uppercase() && !b"\"*/:<>?\\|".contains(&byte)
}

fn is_hex(byte: u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// The bytes of a hex run at the start of `text`, if packing it is worth it.
fn hex_run(text: &[u8]) -> Option<usize> {
    let digits = text.iter().take(2 * usize::from(u8::MAX)).take_while(|&&byte| is_hex(byte)).count();
    (digits >= MIN_HEX_RUN).then_some(digits / 2)
}

/// The digits of packed bytes. The compiler turns the fixed count into vector code.
#[inline]
fn hex_digits<const BYTES: usize>(packed: &[u8; BYTES], digits: &mut [[u8; 2]; BYTES]) {
    let digit = |value: u8| value + b'0' + if value > 9 { b'a' - b'9' - 1 } else { 0 };
    for (pair, &byte) in digits.iter_mut().zip(packed) {
        *pair = [digit(byte >> 4), digit(byte & 15)];
    }
}

// ---------------------------------------------------------------------------
// Symbols
// ---------------------------------------------------------------------------

/// What each code byte stands for.
#[derive(Clone)]
pub(in super::super) struct Symbols {
    text: [u64; 256],
    /// 0 for the codes below `HEX_RUNS.end`.
    len: [u8; 256],
    hex_runs: [u8; HEX_RUNS.end - HEX_RUNS.start],
}

impl Symbols {
    /// Every character stands for itself.
    fn plain() -> Self {
        let mut symbols = Self { text: [0; 256], len: [1; 256], hex_runs: [4, 6, 8, 16, 20, 32] };
        symbols.len[..HEX_RUNS.end].fill(0);
        for (byte, text) in symbols.text.iter_mut().enumerate() {
            *text = byte as u64;
        }
        symbols
    }

    /// Finds the pieces of text that save the most, by encoding `sample` again
    /// and again: each round joins neighbors of the round before.
    pub(super) fn train(sample: &[&str]) -> Self {
        let mut symbols = Self::plain();
        let mut runs: HashMap<usize, usize> = HashMap::new();
        let free: Vec<u8> = (HEX_RUNS.end as u8..=u8::MAX).filter(|&code| !is_plain(code)).collect();
        for round in 0..TRAIN_ROUNDS {
            let encoder = Encoder::new(&symbols);
            let mut gains: HashMap<(u64, u8), usize> = HashMap::new();
            for name in sample {
                let mut previous: Option<(u64, u8)> = None;
                encoder.pieces(name.as_bytes(), |piece| {
                    let Piece::Text { text, len, .. } = piece else {
                        if let (Piece::Hex(digits), 0) = (piece, round) {
                            *runs.entry(digits.len() / 2).or_default() += 1;
                        }
                        previous = None;
                        return;
                    };
                    *gains.entry((text, len)).or_default() += usize::from(len) - 1;
                    if let Some((before, before_len)) = previous.filter(|&(_, len)| usize::from(len) < MAX_SYMBOL) {
                        let joined = usize::from(before_len + len).min(MAX_SYMBOL);
                        let mask = u64::MAX >> (64 - 8 * joined);
                        let both = (before | text << (8 * before_len)) & mask;
                        *gains.entry((both, joined as u8)).or_default() += joined - 1;
                    }
                    previous = Some((text, len));
                });
            }
            let mut best: Vec<((u64, u8), usize)> = gains.into_iter().filter(|&((_, len), _)| len > 1).collect();
            // The symbol breaks ties, so the same names give the same table.
            best.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
            let hex_runs = symbols.hex_runs;
            symbols = Self { hex_runs, ..Self::plain() };
            for (((text, len), _), &code) in best.into_iter().zip(&free) {
                symbols.text[usize::from(code)] = text;
                symbols.len[usize::from(code)] = len;
            }
            if round == 0 {
                let mut common: Vec<(usize, usize)> = std::mem::take(&mut runs).into_iter().collect();
                common.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                for (slot, (pairs, _)) in symbols.hex_runs.iter_mut().zip(common) {
                    *slot = pairs as u8;
                }
            }
        }
        symbols
    }

    pub(in super::super) fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SYMBOL_BYTES);
        out.extend_from_slice(&self.len);
        out.extend(self.text.iter().flat_map(|text| text.to_le_bytes()));
        out.extend_from_slice(&self.hex_runs);
        out
    }

    pub(in super::super) fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (len, rest) = bytes.split_first_chunk::<256>()?;
        let (text, hex_runs) = rest.split_at_checked(256 * 8)?;
        let valid = len.iter().enumerate().all(|(code, &len)| {
            if code < HEX_RUNS.end { len == 0 } else { (1..=MAX_SYMBOL).contains(&usize::from(len)) }
        });
        let mut symbols = Self { text: [0; 256], len: *len, hex_runs: hex_runs.try_into().ok()? };
        for (slot, chunk) in symbols.text.iter_mut().zip(text.as_chunks::<8>().0) {
            *slot = u64::from_le_bytes(*chunk);
        }
        valid.then_some(symbols)
    }

    /// Decodes `code` into `out` from position `at` until `until` bytes are
    /// there. Returns the end, which can be past `until`: it does not cut a
    /// symbol. `None` for corrupt data.
    #[inline]
    fn decode(&self, code: &[u8], out: &mut NameBuf, mut at: usize, until: usize) -> Option<usize> {
        let mut code = code.iter();
        while at < until {
            let byte = usize::from(*code.next()?);
            let len = usize::from(self.len[byte]);
            if len == 0 {
                at = self.decode_other(byte, &mut code, out, at)?;
                continue;
            }
            *out.get_mut(at..)?.first_chunk_mut::<8>()? = self.text[byte].to_le_bytes();
            at += len;
        }
        Some(at)
    }

    /// Decodes a raw byte or a run of hex digits.
    #[inline]
    fn decode_other(&self, byte: usize, code: &mut std::slice::Iter<'_, u8>, out: &mut NameBuf, at: usize) -> Option<usize> {
        if byte == usize::from(RAW) {
            *out.get_mut(at)? = *code.next()?;
            return Some(at + 1);
        }
        let pairs = match byte.checked_sub(HEX_RUNS.start) {
            Some(run) => *self.hex_runs.get(run)?,
            None => *code.next()?,
        };
        let (packed, rest) = code.as_slice().split_at_checked(usize::from(pairs))?;
        let digits = out.get_mut(at..at + 2 * packed.len())?;
        let (chunks, last) = packed.as_chunks::<8>();
        let (digit_chunks, last_digits) = digits.as_chunks_mut::<2>().0.as_chunks_mut::<8>();
        chunks.iter().zip(digit_chunks).for_each(|(packed, digits)| hex_digits(packed, digits));
        for (byte, digits) in last.iter().zip(last_digits) {
            hex_digits(&[*byte], std::array::from_mut(digits));
        }
        *code = rest.iter();
        Some(at + 2 * packed.len())
    }
}

enum Piece<'a> {
    /// A symbol or a character, with its bytes and their number.
    Text { code: u8, text: u64, len: u8 },
    /// An even number of hex digits.
    Hex(&'a [u8]),
}

/// Finds the longest symbol at a position.
struct Encoder<'a> {
    symbols: &'a Symbols,
    /// (first two bytes, text, length, code): longest first for equal starts.
    sorted: Vec<(u16, u64, u8, u8)>,
    /// First two bytes -> range in `sorted`.
    starts: Vec<(u8, u8)>,
}

impl<'a> Encoder<'a> {
    fn new(symbols: &'a Symbols) -> Self {
        let mut sorted: Vec<(u16, u64, u8, u8)> = (HEX_RUNS.end..256)
            .filter(|&code| symbols.len[code] > 1)
            .map(|code| (symbols.text[code] as u16, symbols.text[code], symbols.len[code], code as u8))
            .collect();
        sorted.sort_unstable_by_key(|&(start, text, len, _)| (start, std::cmp::Reverse(len), text));
        let mut starts = vec![(0u8, 0u8); 1 << 16];
        for (at, &(start, ..)) in sorted.iter().enumerate() {
            let (first, count) = &mut starts[usize::from(start)];
            if *count == 0 {
                *first = at as u8;
            }
            *count += 1;
        }
        Self { symbols, sorted, starts }
    }

    fn pieces<'t>(&self, text: &'t [u8], mut put: impl FnMut(Piece<'t>)) {
        let mut rest = text;
        // The end of the last hex run: what is left of an odd run is short.
        while let Some(&byte) = rest.first() {
            if let Some(pairs) = is_hex(byte).then(|| hex_run(rest)).flatten() {
                put(Piece::Hex(&rest[..2 * pairs]));
                rest = &rest[2 * pairs..];
                continue;
            }
            let mut word = [0u8; 8];
            let have = rest.len().min(8);
            word[..have].copy_from_slice(&rest[..have]);
            let word = u64::from_le_bytes(word);
            let (first, count) = self.starts[usize::from(word as u16)];
            let candidates = &self.sorted[usize::from(first)..usize::from(first) + usize::from(count)];
            let found = candidates.iter().find(|&&(_, symbol, len, _)| {
                usize::from(len) <= have && (word ^ symbol) << (64 - 8 * u32::from(len)) == 0
            });
            let (code, text, len) = match found {
                Some(&(_, symbol, len, code)) => (code, symbol, len),
                None if is_plain(byte) => (byte, u64::from(byte), 1),
                None => (RAW, u64::from(byte), 1),
            };
            put(Piece::Text { code, text, len });
            rest = &rest[usize::from(len)..];
        }
    }

    fn encode(&self, text: &[u8], out: &mut Vec<u8>) {
        self.pieces(text, |piece| match piece {
            Piece::Text { code: RAW, text, .. } => out.extend([RAW, text as u8]),
            Piece::Text { code, .. } => out.push(code),
            Piece::Hex(digits) => {
                let pairs = digits.len() / 2;
                match self.symbols.hex_runs.iter().position(|&run| usize::from(run) == pairs) {
                    Some(run) => out.push((HEX_RUNS.start + run) as u8),
                    None => out.extend([HEX, pairs as u8]),
                }
                let value = |digit: u8| if digit <= b'9' { digit - b'0' } else { digit - b'a' + 10 };
                out.extend(digits.as_chunks::<2>().0.iter().map(|&[high, low]| value(high) << 4 | value(low)));
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Pool
// ---------------------------------------------------------------------------

pub(in super::super) struct NamePool {
    /// First name of each byte length; the last one is for 256 bytes and more.
    pub(in super::super) len_offsets: [u32; LEN_BUCKETS],
    pub(in super::super) count: usize,
    pub(in super::super) symbols: Symbols,
    /// The number of names when the symbols were trained.
    pub(in super::super) trained_on: u32,
    pub(in super::super) blocks: Buf<u32>,
    pub(in super::super) data: Buf<u8>,
    /// The lengths of the names of 256 bytes and more.
    pub(in super::super) long_lens: Buf<u16>,
}

impl NamePool {
    /// Checks what can be checked without reading a payload page.
    pub(in super::super) fn check(&self) -> Result<(), String> {
        let long = self.len_offsets[LEN_BUCKETS - 1] as usize;
        if self.len_offsets[0] != 0 || !self.len_offsets.is_sorted() || long > self.count {
            return Err("the length offset table is invalid".into());
        }
        if self.blocks.len() != self.count.div_ceil(BLOCK_NAMES) || self.long_lens.len() != self.count - long {
            return Err("the name sections differ in length".into());
        }
        Ok(())
    }

    /// The length of a name in bytes.
    pub(super) fn len_of(&self, name: usize) -> usize {
        self.len_bucket(name).0
    }

    /// The length of a name, and the names that have the same length for sure.
    fn len_bucket(&self, name: usize) -> (usize, Range<usize>) {
        let long = self.len_offsets[LEN_BUCKETS - 1] as usize;
        if name >= long {
            let len = self.long_lens.get(name - long).map_or(0, usize::from);
            return (len, name..name + 1);
        }
        let len = self.len_offsets.partition_point(|&first| first as usize <= name) - 1;
        (len, self.len_offsets[len] as usize..self.len_offsets[len + 1] as usize)
    }

    /// The names of `len` bytes. All names of 256 bytes and more are together.
    pub(super) fn of_len(&self, len: usize) -> Range<usize> {
        let len = len.min(LEN_BUCKETS - 1);
        let end = self.len_offsets.get(len + 1).map_or(self.count, |&end| end as usize);
        self.len_offsets[len] as usize..end
    }

    pub(super) fn find(&self, name: &str) -> Option<u32> {
        let mut reader = NameReader::new(self, None);
        let within = self.of_len(name.len());
        let end = within.end;
        let at = reader.partition_point(within, |held| by_len(held, name) == Ordering::Less);
        (at < end && reader.text(at) == name).then_some(at as u32)
    }
}

/// The order of the names in a pool.
pub(super) fn by_len(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Space for a name, and for the end of the last symbol.
type NameBuf = [u8; MAX_NAME_BYTES + 8];
const NO_NAME: usize = usize::MAX;

/// Reads names in any order. The next names of the same block are cheap.
pub(super) struct NameReader<'a> {
    pool: &'a NamePool,
    /// The names with the numbers after the pool.
    added: Option<&'a TextPool>,
    data: &'a [u8],
    /// Names with the length `len`.
    same_len: Range<usize>,
    len: usize,
    /// The name in `buf`, the skip table of its block, and where the code of
    /// the name after it starts.
    current: usize,
    skip: &'a [u8; SKIP_BYTES],
    next_code: usize,
    buf: NameBuf,
}

impl<'a> NameReader<'a> {
    pub(super) fn new(pool: &'a NamePool, added: Option<&'a TextPool>) -> Self {
        Self {
            pool,
            added,
            data: pool.data.as_slice(),
            same_len: 0..0,
            len: 0,
            current: NO_NAME,
            skip: &[0; SKIP_BYTES],
            next_code: 0,
            buf: [0; MAX_NAME_BYTES + 8],
        }
    }

    /// The text of a name; "" for a wrong number or corrupt data.
    #[inline]
    pub(super) fn text(&mut self, name: usize) -> &str {
        if name >= self.pool.count {
            return self.added.map_or("", |added| added.get(name - self.pool.count));
        }
        if self.current != name {
            if !self.same_len.contains(&name) {
                (self.len, self.same_len) = self.pool.len_bucket(name);
            }
            let slot = name % BLOCK_NAMES;
            // `buf` has the name before this one. (`current` is `NO_NAME` + 1
            // = 0 at the start, and slot 0 is never read this way.)
            let read = if slot != 0 && self.current.wrapping_add(1) == name {
                self.decode(slot, self.next_code, self.len)
            } else {
                self.read(name)
            };
            self.current = if read.is_some() { name } else { NO_NAME };
            if read.is_none() {
                return "";
            }
        }
        self.buf.get(..self.len).and_then(|bytes| std::str::from_utf8(bytes).ok()).unwrap_or("")
    }

    /// The length of the code of a name, and where the code starts.
    #[inline]
    fn code(&self, slot: usize, position: usize) -> Option<(usize, usize)> {
        match self.skip[2 * slot + 1] {
            LONG_CODE => {
                let len = u16::from_le_bytes(*self.data.get(position..)?.first_chunk()?);
                Some((usize::from(len), position + 2))
            }
            len => Some((usize::from(len), position)),
        }
    }

    /// Decodes the own bytes of a name, up to `until`, after its shared bytes.
    /// Its code starts at `position`.
    #[inline]
    fn decode(&mut self, slot: usize, position: usize, until: usize) -> Option<()> {
        let (len, start) = self.code(slot, position)?;
        let shared = usize::from(self.skip[2 * slot]);
        let done = self.pool.symbols.decode(self.data.get(start..start + len)?, &mut self.buf, shared, until)?;
        self.next_code = start + len;
        // Only a name that is wanted whole has to end with its code.
        (until != self.len || done == until).then_some(())
    }

    fn read(&mut self, name: usize) -> Option<()> {
        let (block, slot) = (name / BLOCK_NAMES, name % BLOCK_NAMES);
        // `buf` helps when it holds an earlier name of this block.
        let (first, mut position) = if self.current / BLOCK_NAMES == block && self.current < name {
            (self.current % BLOCK_NAMES + 1, self.next_code)
        } else {
            let table = self.pool.blocks.get(block)? as usize;
            self.skip = self.data.get(table..)?.first_chunk()?;
            (0, table + SKIP_BYTES)
        };
        let mut positions = [0usize; BLOCK_NAMES];
        for (at, slot_position) in positions.iter_mut().enumerate().take(slot + 1).skip(first) {
            *slot_position = position;
            let (len, start) = self.code(at, position)?;
            position = start + len;
        }
        // Go back to the names that the shared bytes come from. Each one gives
        // its bytes up to `until`.
        let shared = |at: usize| self.skip[2 * at];
        let mut sources = [(0u8, 0u8); BLOCK_NAMES];
        let (mut count, mut until, mut at) = (0, shared(slot), slot);
        while until > 0 && at > first {
            at -= 1;
            if shared(at) < until {
                sources[count] = (at as u8, until);
                count += 1;
                until = shared(at);
            }
        }
        if until > 0 && first == 0 {
            return None;
        }
        for &(at, until) in sources[..count].iter().rev() {
            self.decode(usize::from(at), positions[usize::from(at)], usize::from(until))?;
        }
        self.decode(slot, positions[slot], self.len)
    }

    /// `name` has the first `bytes` of `earlier`, an earlier name of the block
    /// that was read last. Reads no text; false when it is not sure.
    #[inline]
    pub(super) fn starts_like(&self, name: usize, earlier: usize, bytes: usize) -> bool {
        let block = name / BLOCK_NAMES;
        self.current / BLOCK_NAMES == block
            && earlier / BLOCK_NAMES == block
            && (earlier + 1..=name).all(|name| usize::from(self.skip[2 * (name % BLOCK_NAMES)]) >= bytes)
    }

    /// The first name of `within` for which `before` is false. `before` has to
    /// be true for the names up to some point and false after it.
    pub(super) fn partition_point(&mut self, within: Range<usize>, before: impl Fn(&str) -> bool) -> usize {
        // The first name of a block needs no other name, so probe those.
        let (mut low, mut high) = (within.start.div_ceil(BLOCK_NAMES), within.end.div_ceil(BLOCK_NAMES));
        while low < high {
            let middle = low + (high - low) / 2;
            if before(self.text(middle * BLOCK_NAMES)) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        let end = (low * BLOCK_NAMES).min(within.end);
        let start = (low.saturating_sub(1) * BLOCK_NAMES).max(within.start);
        (start..end).find(|&name| !before(self.text(name))).unwrap_or(end)
    }
}

impl Texts for NameReader<'_> {
    fn text(&mut self, name: usize) -> &str {
        NameReader::text(self, name)
    }
}

/// Writes a `NamePool` from names in (length, text) order.
pub(super) struct NameWriter<'a> {
    encoder: Encoder<'a>,
    trained_on: u32,
    len_counts: [u32; LEN_BUCKETS],
    count: usize,
    blocks: Vec<u32>,
    data: Vec<u8>,
    long_lens: Vec<u16>,
    previous: Vec<u8>,
    code: Vec<u8>,
    in_order: bool,
}

impl<'a> NameWriter<'a> {
    pub(super) fn new(symbols: &'a Symbols, trained_on: u32) -> Self {
        Self {
            encoder: Encoder::new(symbols),
            trained_on,
            len_counts: [0; LEN_BUCKETS],
            count: 0,
            blocks: Vec::new(),
            data: Vec::new(),
            long_lens: Vec::new(),
            previous: Vec::new(),
            code: Vec::new(),
            in_order: true,
        }
    }

    pub(super) fn count(&self) -> usize {
        self.count
    }

    /// `name` has at most `MAX_NAME_BYTES` bytes.
    pub(super) fn push(&mut self, name: &str) {
        let name = name.as_bytes();
        self.in_order &= (self.previous.len(), &self.previous[..]) < (name.len(), name);
        let slot = self.count % BLOCK_NAMES;
        let mut shared = 0;
        if slot == 0 {
            self.blocks.push(self.data.len() as u32);
            self.data.resize(self.data.len() + SKIP_BYTES, 0);
        } else {
            let most = usize::from(u8::MAX);
            shared = name.iter().zip(&self.previous).take(most).take_while(|(a, b)| a == b).count();
        }
        self.code.clear();
        self.encoder.encode(&name[shared..], &mut self.code);
        let table = self.blocks.last().map_or(0, |&start| start as usize);
        self.data[table + 2 * slot] = shared as u8;
        self.data[table + 2 * slot + 1] = self.code.len().min(usize::from(LONG_CODE)) as u8;
        if self.code.len() >= usize::from(LONG_CODE) {
            self.data.extend_from_slice(&(self.code.len() as u16).to_le_bytes());
        }
        self.data.extend_from_slice(&self.code);
        self.len_counts[name.len().min(LEN_BUCKETS - 1)] += 1;
        if name.len() >= LEN_BUCKETS - 1 {
            self.long_lens.push(name.len() as u16);
        }
        self.previous.clear();
        self.previous.extend_from_slice(name);
        self.count += 1;
    }

    /// Fails when the names were not in order, which a damaged source gives.
    pub(super) fn finish(self) -> Result<NamePool, String> {
        if !self.in_order {
            return Err("the names are not in order".into());
        }
        let mut len_offsets = [0u32; LEN_BUCKETS];
        let mut before = 0;
        for (offset, count) in len_offsets.iter_mut().zip(self.len_counts) {
            *offset = before;
            before += count;
        }
        Ok(NamePool {
            len_offsets,
            count: self.count,
            symbols: self.encoder.symbols.clone(),
            trained_on: self.trained_on,
            blocks: Buf::owned(self.blocks),
            data: Buf::owned(self.data),
            long_lens: Buf::owned(self.long_lens),
        })
    }
}

/// About `TRAIN_NAMES` numbers spread over `count` names.
pub(super) fn sample(count: usize) -> impl Iterator<Item = usize> {
    (0..count).step_by(count / TRAIN_NAMES + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(names: &[String]) -> NamePool {
        let texts: Vec<&str> = sample(names.len()).map(|name| names[name].as_str()).collect();
        let symbols = Symbols::train(&texts);
        let mut writer = NameWriter::new(&symbols, names.len() as u32);
        names.iter().for_each(|name| writer.push(name));
        let pool = writer.finish().expect("names in order");
        pool.check().expect("a good pool");
        pool
    }

    fn sorted_names() -> Vec<String> {
        let mut names: Vec<String> = (0..700u64)
            .flat_map(|n| {
                let hash = n.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                [
                    format!("{hash:016x}"),
                    format!("lib{hash:x}-{:x}.rlib", hash >> 7),
                    format!("readme-{n}.md"),
                    format!("{n}"),
                    format!("файл-{n}.txt"),
                    format!("report \u{1}\u{7f}\"{n}"),
                ]
            })
            .chain(["a".into(), "é".into(), "ab".repeat(300), "0f".repeat(400), "ж".repeat(380), "x".repeat(255), "x".repeat(256)])
            .collect();
        names.sort_unstable_by(|a, b| by_len(a, b));
        names.dedup();
        names
    }

    #[test]
    fn names_round_trip_in_any_order() {
        let names = sorted_names();
        let pool = pool(&names);
        let mut reader = NameReader::new(&pool, None);
        for (number, name) in names.iter().enumerate() {
            assert_eq!(reader.text(number), name, "in order");
            assert_eq!(pool.len_of(number), name.len());
        }
        for step in [1, 3, 7, 15, 16, 17, 1_001] {
            let mut number = 5;
            for _ in 0..2_000 {
                number = (number + step) % names.len();
                assert_eq!(reader.text(number), names[number], "step {step}");
            }
            for number in (0..names.len()).rev().step_by(step) {
                assert_eq!(reader.text(number), names[number], "back by {step}");
            }
        }
        assert_eq!(reader.text(names.len()), "");
        for (number, name) in names.iter().enumerate() {
            assert_eq!(pool.find(name), Some(number as u32));
            assert_eq!(pool.find(&format!("{name}~")), None);
        }
        assert_eq!(pool.find(""), None);
        assert_eq!(super::tests::pool(&[]).find("a"), None);
    }

    #[test]
    fn a_symbol_table_round_trips_and_a_bad_one_is_refused() {
        let names = sorted_names();
        let bytes = pool(&names).symbols.to_bytes();
        assert_eq!(bytes.len(), SYMBOL_BYTES);
        assert_eq!(Symbols::from_bytes(&bytes).expect("a table").to_bytes(), bytes);
        assert!(Symbols::from_bytes(&bytes[1..]).is_none());
        for (at, bad) in [(0, 1), (100, 0), (100, 9)] {
            let mut bytes = bytes.clone();
            bytes[at] = bad;
            assert!(Symbols::from_bytes(&bytes).is_none());
        }
    }

    #[test]
    fn corrupt_name_data_never_panics() {
        let names = sorted_names();
        let good = pool(&names);
        let bytes = good.data.as_slice().to_vec();
        for seed in 0..400u64 {
            let mut bytes = bytes.clone();
            for flip in 0..40 {
                let at = (seed * 40 + flip).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 16;
                let length = bytes.len() as u64;
                bytes[(at % length) as usize] = (at >> 40) as u8;
            }
            bytes.truncate(bytes.len() - (seed as usize * 13) % bytes.len());
            let bad = NamePool {
                len_offsets: good.len_offsets,
                count: good.count,
                symbols: good.symbols.clone(),
                trained_on: 0,
                blocks: Buf::owned(good.blocks.as_slice().iter().map(|&at| if at % 11 == 3 { u32::MAX - at } else { at }).collect()),
                data: Buf::owned(bytes),
                long_lens: Buf::owned(vec![u16::MAX; good.long_lens.len()]),
            };
            let mut reader = NameReader::new(&bad, None);
            for name in (0..names.len()).step_by(1 + seed as usize % 9) {
                std::hint::black_box(reader.text(name));
            }
            std::hint::black_box(bad.find("readme-1.md"));
        }
    }
}
