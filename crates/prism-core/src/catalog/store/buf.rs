//! Zero-copy backing buffers (`Buf<T>` and `TextBuf`) for immutable segment bases.
//!
//! This module is the sole `unsafe` boundary for memory-mapped snapshot arrays.
//! `TextBuf` always validates UTF-8 on access, eliminating any need for
//! cross-module trust promotion or `from_utf8_unchecked`.

use std::marker::PhantomData;
use std::sync::Arc;

use memmap2::Mmap;

/// Contiguous read-only slice backed either by an owned `Vec<T>` or an aligned
/// region of a memory-mapped snapshot file.
pub(in super::super) enum Buf<T: Copy> {
    Owned(Vec<T>),
    Mapped {
        mmap: Arc<Mmap>,
        offset: usize,
        len: usize,
        _marker: PhantomData<T>,
    },
}

impl<T: Copy> Default for Buf<T> {
    fn default() -> Self {
        Self::Owned(Vec::new())
    }
}

impl<T: Copy> Buf<T> {
    pub(in super::super) fn owned(mut data: Vec<T>) -> Self {
        data.shrink_to_fit();
        Self::Owned(data)
    }

    pub(in super::super) fn mapped(mmap: Arc<Mmap>, offset: usize, len: usize) -> Result<Self, String> {
        let byte_len = len
            .checked_mul(std::mem::size_of::<T>())
            .ok_or("a mapped section overflows usize")?;
        let end = offset.checked_add(byte_len).ok_or("a mapped section overflows usize")?;
        if end > mmap.len() {
            return Err("a mapped section extends past the file".into());
        }
        if len > 0 {
            let addr = mmap.as_ptr() as usize + offset;
            if !addr.is_multiple_of(std::mem::align_of::<T>()) {
                return Err("a mapped section is not aligned".into());
            }
        }
        Ok(Self::Mapped { mmap, offset, len, _marker: PhantomData })
    }

    #[inline]
    pub(in super::super) fn as_slice(&self) -> &[T] {
        match self {
            Self::Owned(v) => v.as_slice(),
            Self::Mapped { mmap, offset, len, .. } => {
                if *len == 0 {
                    &[]
                } else {
                    // SAFETY: `mapped()` verified bounds and alignment, target is
                    // little-endian, and `T` is a plain integer (`u8`/`u16`/`u32`).
                    unsafe { std::slice::from_raw_parts(mmap.as_ptr().add(*offset).cast::<T>(), *len) }
                }
            }
        }
    }

    #[inline]
    pub(in super::super) fn len(&self) -> usize {
        match self {
            Self::Owned(v) => v.len(),
            Self::Mapped { len, .. } => *len,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Owned(v) => v.capacity() * std::mem::size_of::<T>(),
            Self::Mapped { .. } => 0,
        }
    }

    pub(super) fn mapped_bytes(&self) -> usize {
        match self {
            Self::Owned(_) => 0,
            Self::Mapped { len, .. } => len * std::mem::size_of::<T>(),
        }
    }
}

/// UTF-8 byte buffer backed by either owned memory or an immutable `Mmap` slice.
///
/// Every string access checks bounds and UTF-8 validity, so a corrupted or
/// unverified mapped file can never cause undefined behavior or panics.
#[derive(Default)]
pub(in super::super) struct TextBuf {
    buf: Buf<u8>,
}

impl TextBuf {
    pub(super) fn from_string(mut s: String) -> Self {
        s.shrink_to_fit();
        Self { buf: Buf::Owned(s.into_bytes()) }
    }

    pub(in super::super) fn from_buf(buf: Buf<u8>) -> Self {
        Self { buf }
    }

    pub(in super::super) fn validate_utf8(&self) -> Result<(), String> {
        std::str::from_utf8(self.buf.as_slice())
            .map(|_| ())
            .map_err(|_| "a text section is not UTF-8".to_string())
    }

    #[inline]
    pub(in super::super) fn as_str(&self) -> &str {
        std::str::from_utf8(self.buf.as_slice()).unwrap_or("")
    }

    #[inline]
    pub(in super::super) fn slice(&self, start: usize, end: usize) -> &str {
        self.buf
            .as_slice()
            .get(start..end)
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .unwrap_or("")
    }

    #[inline]
    pub(in super::super) fn as_bytes(&self) -> &[u8] {
        self.buf.as_slice()
    }

    #[inline]
    pub(in super::super) fn len(&self) -> usize {
        self.buf.len()
    }

    pub(super) fn heap_bytes(&self) -> usize {
        self.buf.heap_bytes()
    }

    pub(super) fn mapped_bytes(&self) -> usize {
        self.buf.mapped_bytes()
    }
}
