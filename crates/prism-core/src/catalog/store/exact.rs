//! The exact names of base entries: how a name is written, when that is not
//! all lowercase.
//!
//! Nearly every name has one form for all its entries. If that form differs
//! from the lowercase name, a bit for each byte tells the capital letters. A
//! name with several forms, or with one that the bits cannot give (a special
//! letter), is "odd": its forms are stored as text, with a code for each entry.

use std::collections::HashMap;

use super::buf::{Buf, RankBits, RankBitsWriter};
use super::names::NamePool;
use super::LEN_BUCKETS;

pub(in super::super) struct ExactNames {
    /// One bit per name: some entry has another form than the lowercase name.
    pub(in super::super) cased: RankBits,
    /// The capital bits of each cased name. All zero: the name is odd.
    pub(in super::super) capitals: Buf<u8>,
    /// Cased names before the first name of each byte length.
    pub(in super::super) cased_before: [u32; LEN_BUCKETS],
    /// Where the capital bits of each byte length start. Not stored.
    offsets: [usize; LEN_BUCKETS],
    /// The odd names, ascending, and where each one starts in `odd_data`.
    pub(in super::super) odd_names: Buf<u32>,
    pub(in super::super) odd_offsets: Buf<u32>,
    pub(in super::super) odd_data: Buf<u8>,
}

/// The bytes of the capital bits of a name of `len` bytes. The names of 256
/// bytes and more differ in length, so they are odd.
fn stride(len: usize) -> usize {
    if len < LEN_BUCKETS - 1 { len.div_ceil(8) } else { 0 }
}

impl ExactNames {
    pub(in super::super) fn new(
        cased: RankBits,
        capitals: Buf<u8>,
        cased_before: [u32; LEN_BUCKETS],
        odd_names: Buf<u32>,
        odd_offsets: Buf<u32>,
        odd_data: Buf<u8>,
    ) -> Result<Self, String> {
        let mut offsets = [0; LEN_BUCKETS];
        for len in 1..LEN_BUCKETS {
            let names = cased_before[len].checked_sub(cased_before[len - 1]);
            let names = names.ok_or("the cased names are not in order")? as usize;
            offsets[len] = offsets[len - 1] + names * stride(len - 1);
        }
        if cased_before[0] != 0 || offsets[LEN_BUCKETS - 1] != capitals.len() || odd_names.len() != odd_offsets.len() {
            return Err("the exact name sections differ in length".into());
        }
        Ok(Self { cased, capitals, cased_before, offsets, odd_names, odd_offsets, odd_data })
    }

    /// `None`: not cased. `Some(None)`: odd. Otherwise the capital bits.
    fn capitals_of(&self, name: usize, len: usize) -> Option<Option<&[u8]>> {
        if !self.cased.get(name) {
            return None;
        }
        let bucket = len.min(LEN_BUCKETS - 1);
        let nth = self.cased.rank(name).saturating_sub(self.cased_before[bucket] as usize);
        let start = self.offsets[bucket] + nth * stride(bucket);
        let bits = self.capitals.as_slice().get(start..start + stride(bucket)).unwrap_or(&[]);
        Some(bits.iter().any(|&byte| byte != 0).then_some(bits))
    }

    /// The form of the odd name `name` that its entry number `nth` has.
    fn odd_form(&self, name: usize, nth: usize) -> Option<&str> {
        let at = self.odd_names.as_slice().binary_search(&u32::try_from(name).ok()?).ok()?;
        let data = self.odd_data.as_slice().get(self.odd_offsets.get(at)? as usize..)?;
        let number = |at: usize| Some(u32::from_le_bytes(*data.get(at..)?.first_chunk()?) as usize);
        // Forms, entries, the end of each form, the forms, a code per entry.
        let (forms, entries) = (number(0)?, number(4)?);
        let end_of = |form: usize| number(form.checked_mul(4)?.checked_add(8)?);
        let text = forms.checked_mul(4)?.checked_add(8)?;
        let codes = data.get(text.checked_add(end_of(forms.checked_sub(1)?)?)?..)?;
        if nth >= entries {
            return None;
        }
        let form = if forms <= 256 {
            usize::from(*codes.get(nth)?)
        } else {
            u32::from_le_bytes(*codes.get(nth.checked_mul(4)?..)?.first_chunk()?) as usize
        };
        let start = if form == 0 { 0 } else { end_of(form - 1)? };
        let end = (form < forms).then(|| end_of(form)).flatten()?;
        std::str::from_utf8(data.get(text..)?.get(start..end)?).ok()
    }

    /// Adds the exact name of an entry of `name` to `out`. `nth` gives the
    /// position of the entry among those of the name.
    pub(super) fn push_to(&self, out: &mut String, name: usize, lower: &str, nth: impl FnOnce() -> usize) {
        match self.capitals_of(name, lower.len()) {
            None => out.push_str(lower),
            Some(Some(bits)) => capitalize(lower, bits, out),
            Some(None) => out.push_str(self.odd_form(name, nth()).unwrap_or(lower)),
        }
    }

    /// The length of that exact name. Needs no text: capital bits never change it.
    pub(super) fn len_of(&self, name: usize, lower_len: usize, nth: impl FnOnce() -> usize) -> usize {
        match self.capitals_of(name, lower_len) {
            Some(None) => self.odd_form(name, nth()).map_or(lower_len, str::len),
            _ => lower_len,
        }
    }
}

/// `lower` with a capital letter at each byte position that is set in `bits`.
fn capitalize(lower: &str, bits: &[u8], out: &mut String) {
    if lower.is_ascii() {
        let start = out.len();
        out.push_str(lower);
        for (byte, &bits) in bits.iter().enumerate().filter(|(_, bits)| **bits != 0) {
            for at in (0..8).filter(|bit| bits >> bit & 1 != 0).map(|bit| start + 8 * byte + bit) {
                if let Some(letter) = out.get_mut(at..at + 1) {
                    letter.make_ascii_uppercase();
                }
            }
        }
        return;
    }
    let capital = |at: usize| bits.get(at / 8).is_some_and(|byte| byte >> (at % 8) & 1 != 0);
    out.reserve(lower.len());
    for (at, letter) in lower.char_indices() {
        match capital(at).then(|| upper_of(letter)).flatten() {
            Some(upper) => out.push(upper),
            None => out.push(letter),
        }
    }
}

/// The capital form of a letter when it is one letter.
fn upper_of(letter: char) -> Option<char> {
    if letter.is_ascii() {
        return Some(letter.to_ascii_uppercase());
    }
    let mut upper = letter.to_uppercase();
    upper.next().filter(|_| upper.next().is_none())
}

/// The bits that turn `lower` into `exact`, if there are such bits.
fn capital_bits(lower: &str, exact: &str) -> Option<Vec<u8>> {
    if lower.len() != exact.len() || lower.len() >= LEN_BUCKETS - 1 {
        return None;
    }
    let mut bits = vec![0u8; stride(lower.len())];
    let mut capitals = exact.char_indices();
    for (at, letter) in lower.char_indices() {
        let (exact_at, wanted) = capitals.next()?;
        if at != exact_at || (letter != wanted && upper_of(letter) != Some(wanted)) {
            return None;
        }
        if letter != wanted {
            bits[at / 8] |= 1 << (at % 8);
        }
    }
    Some(bits)
}

/// Collects the forms of one name after the other.
#[derive(Default)]
pub(super) struct ExactWriter {
    cased: RankBitsWriter,
    cased_count: u32,
    capitals: Vec<u8>,
    odd_names: Vec<u32>,
    odd_offsets: Vec<u32>,
    odd_data: Vec<u8>,
    names: usize,
    // The current name.
    lower: String,
    forms: Vec<String>,
    form_numbers: HashMap<String, u32>,
    codes: Vec<u32>,
}

/// So many forms are searched one by one.
const FEW_FORMS: usize = 16;

impl ExactWriter {
    pub(super) fn start(&mut self, lower: &str) {
        self.lower.clear();
        self.lower.push_str(lower);
        self.forms.clear();
        self.form_numbers.clear();
        self.codes.clear();
    }

    /// The exact name of the next entry of the current name.
    pub(super) fn entry(&mut self, exact: &str) {
        let last = self.codes.last().copied().unwrap_or(0) as usize;
        let known = if self.forms.get(last).is_some_and(|form| form == exact) {
            Some(last)
        } else if self.forms.len() <= FEW_FORMS {
            self.forms.iter().position(|form| form == exact)
        } else {
            if self.form_numbers.is_empty() {
                let numbered = self.forms.iter().enumerate().map(|(number, form)| (form.clone(), number as u32));
                self.form_numbers.extend(numbered);
            }
            self.form_numbers.get(exact).map(|&number| number as usize)
        };
        let form = known.unwrap_or_else(|| {
            if self.forms.len() > FEW_FORMS {
                self.form_numbers.insert(exact.to_owned(), self.forms.len() as u32);
            }
            self.forms.push(exact.to_owned());
            self.forms.len() - 1
        });
        self.codes.push(form as u32);
    }

    /// The current name has all its entries.
    pub(super) fn end(&mut self) {
        let name = self.names;
        self.names += 1;
        let lowercase = self.forms.iter().all(|form| *form == self.lower);
        self.cased.push(!lowercase);
        if lowercase {
            return;
        }
        self.cased_count += 1;
        let bits = if let [form] = &self.forms[..] { capital_bits(&self.lower, form) } else { None };
        if let Some(bits) = bits {
            self.capitals.extend_from_slice(&bits);
            return;
        }
        self.capitals.resize(self.capitals.len() + stride(self.lower.len()), 0);
        self.odd_names.push(name as u32);
        self.odd_offsets.push(self.odd_data.len() as u32);
        self.odd_data.extend((self.forms.len() as u32).to_le_bytes());
        self.odd_data.extend((self.codes.len() as u32).to_le_bytes());
        let mut end = 0;
        for form in &self.forms {
            end += form.len() as u32;
            self.odd_data.extend(end.to_le_bytes());
        }
        self.forms.iter().for_each(|form| self.odd_data.extend_from_slice(form.as_bytes()));
        if self.forms.len() <= 256 {
            self.odd_data.extend(self.codes.iter().map(|&code| code as u8));
        } else {
            self.odd_data.extend(self.codes.iter().flat_map(|code| code.to_le_bytes()));
        }
    }

    pub(super) fn finish(self, names: &NamePool) -> Result<ExactNames, String> {
        let cased = self.cased.finish();
        let cased_before = std::array::from_fn(|len| cased.rank(names.len_offsets[len] as usize) as u32);
        ExactNames::new(
            cased,
            Buf::owned(self.capitals),
            cased_before,
            Buf::owned(self.odd_names),
            Buf::owned(self.odd_offsets),
            Buf::owned(self.odd_data),
        )
    }
}
