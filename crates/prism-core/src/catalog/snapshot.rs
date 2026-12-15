//! Zero-copy memory-mapped snapshot file (`file-index.bin`, format v6).
//!
//! Layout (all numbers little-endian; every section payload starts on an
//! 8-byte boundary so `u16` and `u32` arrays map directly from the file with
//! zero heap copy):
//!
//! ```text
//! header (16 bytes): magic ("PRISMIDX") | version (u32 = 6) | reserved (u32 = 0)
//! section: volume count (u32, <= 256)
//! per volume, 16 aligned sections:
//!   meta,
//!   len_offsets ([u32; 257]),
//!   names_text, names_ends, names_masks, names_heads,
//!   variants_text, variants_ends, variants_lower,
//!   parent, display, flags, seq, next,
//!   record_keys (sorted ascending), record_vals
//! section: trailer ("PRISM-END")
//! ```
//!
//! Each section starts at an 8-byte aligned offset:
//! `length (u64)` | `payload ([u8; length])` | `crc32 (u32)` | `zero pad (0..7 bytes)`.
//!
//! Saves stream directly to a unique temp file through a 1 MiB `BufWriter`,
//! sync to disk, and atomically replace `path` so saving never allocates a full
//! copy of the index in RAM.

#[cfg(not(target_endian = "little"))]
compile_error!("file-index snapshot v6 requires a little-endian target");

use std::cmp::Ordering;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;

use crc32fast::Hasher as Crc;
use memmap2::Mmap;

use super::store::{
    Base, Buf, Segment, TextBuf, VolumeBackend, VolumeMeta, LEN_BUCKETS, NONE, VARIANT_TAG,
};

const MAGIC: &[u8; 8] = b"PRISMIDX";
const VERSION: u32 = 6;
const HEADER_LEN: usize = 16;
const TRAILER: &[u8] = b"PRISM-END";
const MAX_VOLUMES: u32 = 256;
/// Elements converted per write batch.
const CHUNK: usize = 1 << 14;
/// Streaming file buffer size (1 MiB).
const WRITE_BUF_BYTES: usize = 1 << 20;

fn pad_for(offset: u64) -> usize {
    ((8 - (offset % 8)) % 8) as usize
}

struct StreamOut {
    writer: BufWriter<File>,
    pos: u64,
    scratch: Vec<u8>,
}

impl StreamOut {
    fn create(path: &Path) -> Result<Self, String> {
        if let Some(folder) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(folder).map_err(|e| format!("create snapshot folder: {e}"))?;
        }
        let file = File::create(path).map_err(|e| format!("create snapshot file: {e}"))?;
        Ok(Self {
            writer: BufWriter::with_capacity(WRITE_BUF_BYTES, file),
            pos: 0,
            scratch: Vec::with_capacity(CHUNK * 4),
        })
    }

    fn raw(&mut self, data: &[u8]) -> Result<(), String> {
        self.writer
            .write_all(data)
            .map_err(|e| format!("write snapshot: {e}"))?;
        self.pos += data.len() as u64;
        Ok(())
    }

    fn section(
        &mut self,
        length: u64,
        fill: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<(), String>) -> Result<(), String>,
    ) -> Result<(), String> {
        debug_assert_eq!(self.pos % 8, 0);
        self.raw(&length.to_le_bytes())?;
        let mut crc = Crc::new();
        let mut written = 0u64;
        {
            let writer = &mut self.writer;
            let pos = &mut self.pos;
            let mut put = |data: &[u8]| -> Result<(), String> {
                crc.update(data);
                written += data.len() as u64;
                writer
                    .write_all(data)
                    .map_err(|e| format!("write snapshot: {e}"))?;
                *pos += data.len() as u64;
                Ok(())
            };
            fill(&mut put)?;
        }
        if written != length {
            return Err("a section has the wrong length".into());
        }
        self.raw(&crc.finalize().to_le_bytes())?;
        let pad = pad_for(self.pos);
        if pad > 0 {
            static ZEROS: [u8; 7] = [0; 7];
            self.raw(&ZEROS[..pad])?;
        }
        Ok(())
    }

    fn bytes_section(&mut self, data: &[u8]) -> Result<(), String> {
        self.section(data.len() as u64, |put| put(data))
    }

    fn two_bytes_section(&mut self, a: &[u8], b: &[u8]) -> Result<(), String> {
        self.section((a.len() + b.len()) as u64, |put| {
            put(a)?;
            if !b.is_empty() {
                put(b)?;
            }
            Ok(())
        })
    }

    fn u32_iter_section(
        &mut self,
        count: usize,
        mut iter: impl Iterator<Item = u32>,
    ) -> Result<(), String> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = self.section(count as u64 * 4, |put| {
            let mut remaining = count;
            while remaining > 0 {
                let take = remaining.min(CHUNK);
                scratch.clear();
                for _ in 0..take {
                    let value = iter.next().ok_or_else(|| "short u32 iterator".to_string())?;
                    scratch.extend_from_slice(&value.to_le_bytes());
                }
                put(&scratch)?;
                remaining -= take;
            }
            Ok(())
        });
        self.scratch = scratch;
        result
    }

    fn u16_iter_section(
        &mut self,
        count: usize,
        mut iter: impl Iterator<Item = u16>,
    ) -> Result<(), String> {
        let mut scratch = std::mem::take(&mut self.scratch);
        let result = self.section(count as u64 * 2, |put| {
            let mut remaining = count;
            while remaining > 0 {
                let take = remaining.min(CHUNK);
                scratch.clear();
                for _ in 0..take {
                    let value = iter.next().ok_or_else(|| "short u16 iterator".to_string())?;
                    scratch.extend_from_slice(&value.to_le_bytes());
                }
                put(&scratch)?;
                remaining -= take;
            }
            Ok(())
        });
        self.scratch = scratch;
        result
    }

    fn u32_slice_section(&mut self, data: &[u32]) -> Result<(), String> {
        // SAFETY: little-endian target verified at compile time; &[u32] reinterpreted as bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), std::mem::size_of_val(data))
        };
        self.bytes_section(bytes)
    }

    fn u16_slice_section(&mut self, data: &[u16]) -> Result<(), String> {
        // SAFETY: little-endian target verified at compile time; &[u16] reinterpreted as bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), std::mem::size_of_val(data))
        };
        self.bytes_section(bytes)
    }

    fn finish(mut self) -> Result<u64, String> {
        self.writer
            .flush()
            .map_err(|e| format!("flush snapshot: {e}"))?;
        let file = self
            .writer
            .into_inner()
            .map_err(|e| format!("flush snapshot: {e}"))?;
        file.sync_all().map_err(|e| format!("sync snapshot: {e}"))?;
        Ok(self.pos)
    }
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn meta_bytes(meta: &VolumeMeta) -> Vec<u8> {
    let mut out = Vec::new();
    put_text(&mut out, &meta.volume_id);
    put_text(&mut out, &meta.mount_path);
    out.extend_from_slice(&meta.root_record.to_le_bytes());
    out.push(match meta.backend {
        VolumeBackend::Journal => 0,
        VolumeBackend::Walk => 1,
    });
    out.extend_from_slice(&meta.journal_id.to_le_bytes());
    out.extend_from_slice(&meta.next_usn.to_le_bytes());
    out.extend_from_slice(&meta.exclusions.to_le_bytes());
    out
}

/// Streams `segments` directly to `path` and syncs it to disk. Returns the
/// file size in bytes.
pub(super) fn write_stream(path: &Path, segments: &[&Segment]) -> Result<u64, String> {
    let mut out = StreamOut::create(path)?;
    out.raw(MAGIC)?;
    out.raw(&VERSION.to_le_bytes())?;
    out.raw(&0u32.to_le_bytes())?;
    out.bytes_section(&(segments.len() as u32).to_le_bytes())?;
    for segment in segments {
        write_segment(&mut out, segment)?;
    }
    out.bytes_section(TRAILER)?;
    out.finish()
}

fn write_segment(out: &mut StreamOut, segment: &Segment) -> Result<(), String> {
    out.bytes_section(&meta_bytes(&segment.meta))?;
    if segment.delta_is_empty() {
        let base = segment.base_ref();
        out.u32_slice_section(&base.len_offsets)?;
        out.bytes_section(base.names_text.as_bytes())?;
        out.u32_slice_section(base.names_ends.as_slice())?;
        out.u32_slice_section(base.names_masks.as_slice())?;
        out.u32_slice_section(base.names_heads.as_slice())?;
        out.bytes_section(base.variants_text.as_bytes())?;
        out.u32_slice_section(base.variants_ends.as_slice())?;
        out.u32_slice_section(base.variants_lower.as_slice())?;
        out.u32_slice_section(base.parent.as_slice())?;
        out.u32_slice_section(base.display.as_slice())?;
        out.u16_slice_section(base.flags.as_slice())?;
        out.u16_slice_section(base.seq.as_slice())?;
        out.u32_slice_section(base.next.as_slice())?;
        out.u32_slice_section(base.record_keys.as_slice())?;
        out.u32_slice_section(base.record_vals.as_slice())?;
        return Ok(());
    }

    let base = segment.base_ref();
    let delta = segment.delta_ref();
    let base_names = base.names_ends.len();
    let delta_names = delta.names_ends.len();
    let name_count = segment.name_count();
    let variant_count = segment.variant_count();
    let entry_count = segment.entries();

    if delta_names == 0 {
        // No new lowercase names were added in delta: base ordering and
        // `len_offsets` stay exact; stream directly without remapping.
        out.u32_slice_section(&base.len_offsets)?;
        out.bytes_section(base.names_text.as_bytes())?;
        out.u32_slice_section(base.names_ends.as_slice())?;
        out.u32_slice_section(base.names_masks.as_slice())?;
        out.u32_iter_section(base_names, (0..base_names).map(|n| segment.name_head(n)))?;

        out.two_bytes_section(base.variants_text.as_bytes(), delta.variants_text.as_bytes())?;
        let base_var_bytes = base.variants_text.len() as u32;
        out.u32_iter_section(
            variant_count,
            base.variants_ends
                .as_slice()
                .iter()
                .copied()
                .chain(delta.variants_ends.iter().map(|&end| base_var_bytes + end)),
        )?;
        out.u32_iter_section(
            variant_count,
            base.variants_lower
                .as_slice()
                .iter()
                .copied()
                .chain(delta.variants_lower.iter().copied()),
        )?;

        out.u32_iter_section(entry_count, (0..entry_count).map(|e| segment.parent_of(e)))?;
        out.u32_iter_section(entry_count, (0..entry_count).map(|e| segment.display_of(e)))?;
        out.u16_iter_section(entry_count, (0..entry_count).map(|e| segment.flags_of(e)))?;
        out.u16_iter_section(entry_count, (0..entry_count).map(|e| segment.seq_of(e)))?;
        out.u32_iter_section(entry_count, (0..entry_count).map(|e| segment.next_of(e)))?;
    } else {
        // Linear 2-way merge of sorted `base` names and newly added `delta`
        // names so the saved v6 snapshot preserves the `(len, lex)` invariant.
        let mut delta_order: Vec<u32> = (0..delta_names as u32).collect();
        delta_order.sort_unstable_by(|&a, &b| {
            let sa = delta.name_str(a as usize);
            let sb = delta.name_str(b as usize);
            sa.len().cmp(&sb.len()).then_with(|| sa.cmp(sb))
        });

        let mut order: Vec<u32> = Vec::with_capacity(name_count);
        let mut old_to_new: Vec<u32> = vec![0; name_count];
        let mut counts = [0u32; LEN_BUCKETS];
        let mut total_text_bytes = 0u64;
        let (mut bi, mut di) = (0usize, 0usize);
        while bi < base_names && di < delta_names {
            let b_str = base.name_str(bi);
            let d_local = delta_order[di] as usize;
            let d_str = delta.name_str(d_local);
            let take_base = match b_str.len().cmp(&d_str.len()).then_with(|| b_str.cmp(d_str)) {
                Ordering::Less | Ordering::Equal => true,
                Ordering::Greater => false,
            };
            let (old_id, len) = if take_base {
                bi += 1;
                ((bi - 1) as u32, b_str.len())
            } else {
                di += 1;
                ((base_names + d_local) as u32, d_str.len())
            };
            let new_id = order.len() as u32;
            order.push(old_id);
            old_to_new[old_id as usize] = new_id;
            counts[len.min(256)] += 1;
            total_text_bytes += len as u64;
        }
        while bi < base_names {
            let len = base.name_len(bi);
            let old_id = bi as u32;
            let new_id = order.len() as u32;
            order.push(old_id);
            old_to_new[old_id as usize] = new_id;
            counts[len.min(256)] += 1;
            total_text_bytes += len as u64;
            bi += 1;
        }
        while di < delta_names {
            let d_local = delta_order[di] as usize;
            let len = delta.name_len(d_local);
            let old_id = (base_names + d_local) as u32;
            let new_id = order.len() as u32;
            order.push(old_id);
            old_to_new[old_id as usize] = new_id;
            counts[len.min(256)] += 1;
            total_text_bytes += len as u64;
            di += 1;
        }

        let mut len_offsets = [0u32; LEN_BUCKETS];
        let mut acc = 0u32;
        for l in 0..LEN_BUCKETS {
            len_offsets[l] = acc;
            acc += counts[l];
        }
        out.u32_slice_section(&len_offsets)?;

        out.section(total_text_bytes, |put| {
            let mut batch = Vec::with_capacity(CHUNK * 4);
            for &old_id in &order {
                let bytes = segment.name_str(old_id as usize).as_bytes();
                if batch.len() + bytes.len() > CHUNK * 4 && !batch.is_empty() {
                    put(&batch)?;
                    batch.clear();
                }
                batch.extend_from_slice(bytes);
            }
            if !batch.is_empty() {
                put(&batch)?;
            }
            Ok(())
        })?;

        let mut running_end = 0u32;
        out.u32_iter_section(
            name_count,
            order.iter().map(|&old_id| {
                running_end += segment.name_str(old_id as usize).len() as u32;
                running_end
            }),
        )?;
        out.u32_iter_section(
            name_count,
            order.iter().map(|&old_id| segment.name_mask(old_id as usize)),
        )?;
        out.u32_iter_section(
            name_count,
            order.iter().map(|&old_id| segment.name_head(old_id as usize)),
        )?;

        out.two_bytes_section(base.variants_text.as_bytes(), delta.variants_text.as_bytes())?;
        let base_var_bytes = base.variants_text.len() as u32;
        out.u32_iter_section(
            variant_count,
            base.variants_ends
                .as_slice()
                .iter()
                .copied()
                .chain(delta.variants_ends.iter().map(|&end| base_var_bytes + end)),
        )?;
        out.u32_iter_section(
            variant_count,
            base.variants_lower
                .as_slice()
                .iter()
                .copied()
                .chain(delta.variants_lower.iter().copied())
                .map(|old_lower| old_to_new[old_lower as usize]),
        )?;

        out.u32_iter_section(entry_count, (0..entry_count).map(|e| segment.parent_of(e)))?;
        out.u32_iter_section(
            entry_count,
            (0..entry_count).map(|e| {
                let d = segment.display_of(e);
                if d != NONE && d & VARIANT_TAG == 0 {
                    old_to_new[d as usize]
                } else {
                    d
                }
            }),
        )?;
        out.u16_iter_section(entry_count, (0..entry_count).map(|e| segment.flags_of(e)))?;
        out.u16_iter_section(entry_count, (0..entry_count).map(|e| segment.seq_of(e)))?;
        out.u32_iter_section(entry_count, (0..entry_count).map(|e| segment.next_of(e)))?;
    }

    let (keys, vals) = segment.merged_records();
    out.u32_slice_section(&keys)?;
    out.u32_slice_section(&vals)?;
    Ok(())
}

/// Writes one raw `Base` + `VolumeMeta` atomically to `path` (corruption tests).
#[cfg(test)]
pub(super) fn write_base(path: &Path, meta: &VolumeMeta, base: &Base) -> Result<u64, String> {
    let mut out = StreamOut::create(path)?;
    out.raw(MAGIC)?;
    out.raw(&VERSION.to_le_bytes())?;
    out.raw(&0u32.to_le_bytes())?;
    out.bytes_section(&1u32.to_le_bytes())?;
    out.bytes_section(&meta_bytes(meta))?;
    out.u32_slice_section(&base.len_offsets)?;
    out.bytes_section(base.names_text.as_bytes())?;
    out.u32_slice_section(base.names_ends.as_slice())?;
    out.u32_slice_section(base.names_masks.as_slice())?;
    out.u32_slice_section(base.names_heads.as_slice())?;
    out.bytes_section(base.variants_text.as_bytes())?;
    out.u32_slice_section(base.variants_ends.as_slice())?;
    out.u32_slice_section(base.variants_lower.as_slice())?;
    out.u32_slice_section(base.parent.as_slice())?;
    out.u32_slice_section(base.display.as_slice())?;
    out.u16_slice_section(base.flags.as_slice())?;
    out.u16_slice_section(base.seq.as_slice())?;
    out.u32_slice_section(base.next.as_slice())?;
    out.u32_slice_section(base.record_keys.as_slice())?;
    out.u32_slice_section(base.record_vals.as_slice())?;
    out.bytes_section(TRAILER)?;
    out.finish()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReadMode {
    /// Full CRC32 + UTF-8 + structural verification.
    Verify,
    /// Header, volume count, metadata, `len_offsets`, section bounds/alignment,
    /// and trailer only (zero payload page faults; safe lazy UTF-8).
    Fast,
    /// Same fast mapping as `Fast` for a file this process just streamed and
    /// synced (`utf8_verified = true`).
    Trusted,
}

struct MmapIn {
    mmap: Arc<Mmap>,
    pos: usize,
    mode: ReadMode,
}

impl MmapIn {
    fn open(path: &Path, mode: ReadMode) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let len = file.metadata().map_err(|e| e.to_string())?.len();
        if len < HEADER_LEN as u64 {
            return Err("the file is truncated".into());
        }
        // SAFETY: Prism-owned snapshot file replaced atomically via unique temp file.
        let mmap = unsafe { Mmap::map(&file) }.map_err(|e| format!("mmap snapshot: {e}"))?;
        Ok(Self {
            mmap: Arc::new(mmap),
            pos: 0,
            mode,
        })
    }

    fn take(&mut self, count: usize) -> Result<&[u8], String> {
        let end = self.pos.checked_add(count).ok_or("the file is truncated")?;
        if end > self.mmap.len() {
            return Err("the file is truncated".into());
        }
        let slice = &self.mmap[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    /// Reads the next aligned section header, verifies CRC32 and zero padding
    /// in `ReadMode::Verify`, and advances past payload, checksum, and pad.
    fn next_section(&mut self) -> Result<(usize, usize), String> {
        if !self.pos.is_multiple_of(8) {
            return Err("unaligned section".into());
        }
        let len_bytes = self.take(8)?;
        let length_u64 = u64::from_le_bytes(len_bytes.try_into().unwrap());
        let length =
            usize::try_from(length_u64).map_err(|_| "a section is longer than the file")?;
        let payload_offset = self.pos;
        let crc_pos = payload_offset
            .checked_add(length)
            .ok_or("a section is longer than the file")?;
        let payload_end = crc_pos
            .checked_add(4)
            .ok_or("a section is longer than the file")?;
        if payload_end > self.mmap.len() {
            return Err("a section is longer than the file".into());
        }
        self.pos = payload_end;
        let verify = self.mode == ReadMode::Verify;
        let pad = pad_for(self.pos as u64);
        if pad > 0 {
            let pad_bytes = self.take(pad)?;
            if verify && pad_bytes.iter().any(|&b| b != 0) {
                return Err("corrupt section padding".into());
            }
        }
        if verify {
            let payload = &self.mmap[payload_offset..crc_pos];
            let stored = u32::from_le_bytes(self.mmap[crc_pos..payload_end].try_into().unwrap());
            let mut crc = Crc::new();
            crc.update(payload);
            if crc.finalize() != stored {
                return Err("a checksum does not match".into());
            }
        }
        Ok((payload_offset, length))
    }

    fn bytes_slice(&mut self) -> Result<&[u8], String> {
        let (offset, len) = self.next_section()?;
        Ok(&self.mmap[offset..offset + len])
    }

    fn len_offsets(&mut self) -> Result<[u32; LEN_BUCKETS], String> {
        let slice = self.bytes_slice()?;
        if slice.len() != LEN_BUCKETS * 4 {
            return Err("the length offset table has a wrong length".into());
        }
        let mut out = [0u32; LEN_BUCKETS];
        let (chunks, _) = slice.as_chunks::<4>();
        for (dst, &chunk) in out.iter_mut().zip(chunks) {
            *dst = u32::from_le_bytes(chunk);
        }
        Ok(out)
    }

    fn text_buf(&mut self) -> Result<TextBuf, String> {
        let (offset, len) = self.next_section()?;
        let buf = Buf::<u8>::mapped(Arc::clone(&self.mmap), offset, len)?;
        match self.mode {
            ReadMode::Verify => {
                let text = TextBuf::from_buf_unverified(buf);
                text.validate_utf8()?;
                Ok(text)
            }
            ReadMode::Fast => Ok(TextBuf::from_buf_unverified(buf)),
            ReadMode::Trusted => Ok(TextBuf::from_buf_trusted(buf)),
        }
    }

    fn u32_buf(&mut self) -> Result<Buf<u32>, String> {
        let (offset, len) = self.next_section()?;
        if !len.is_multiple_of(4) {
            return Err("a number section has a wrong length".into());
        }
        Buf::<u32>::mapped(Arc::clone(&self.mmap), offset, len / 4)
    }

    fn u16_buf(&mut self) -> Result<Buf<u16>, String> {
        let (offset, len) = self.next_section()?;
        if !len.is_multiple_of(2) {
            return Err("a number section has a wrong length".into());
        }
        Buf::<u16>::mapped(Arc::clone(&self.mmap), offset, len / 2)
    }
}

/// A cursor over the bytes of a meta section.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        if count > self.0.len() {
            return Err("the volume header is short".into());
        }
        let (head, tail) = self.0.split_at(count);
        self.0 = tail;
        Ok(head)
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| "short")?))
    }

    fn text(&mut self) -> Result<String, String> {
        let length = self.take(4)?;
        let length = u32::from_le_bytes([length[0], length[1], length[2], length[3]]) as usize;
        String::from_utf8(self.take(length)?.to_vec())
            .map_err(|_| "the volume header is not UTF-8".to_string())
    }
}

fn parse_meta(bytes: &[u8]) -> Result<VolumeMeta, String> {
    let mut cursor = Cursor(bytes);
    let volume_id = cursor.text()?;
    let mount_path = cursor.text()?;
    let root_record = cursor.u64()?;
    let backend = match cursor.take(1)?[0] {
        0 => VolumeBackend::Journal,
        1 => VolumeBackend::Walk,
        _ => return Err("an unknown volume backend".into()),
    };
    let journal_id = cursor.u64()?;
    let next_usn = cursor.u64()? as i64;
    let exclusions = cursor.u64()?;
    if !cursor.0.is_empty() {
        return Err("the volume header has a tail".into());
    }
    Ok(VolumeMeta {
        volume_id,
        mount_path,
        root_record,
        backend,
        journal_id,
        next_usn,
        exclusions,
    })
}

/// Reads and fully verifies a memory-mapped v6 snapshot into zero-copy segments.
pub(super) fn read(path: &Path) -> Result<Vec<Segment>, String> {
    read_inner(path, ReadMode::Verify)
}

/// Maps a v6 snapshot without faulting payload pages or running full-file CRC;
/// verifies header, version, volume count, metadata, `len_offsets`, section
/// bounds/alignment, and trailer in sub-millisecond time. Call `verify_file`
/// asynchronously to scrub the full file.
pub(super) fn read_fast(path: &Path) -> Result<Vec<Segment>, String> {
    read_inner(path, ReadMode::Fast)
}

/// Re-maps a snapshot file that `FileStore::save` just streamed and synced,
/// skipping redundant full-file CRC and bounds scans so the write lock stays
/// sub-millisecond.
pub(super) fn read_trusted(path: &Path) -> Result<Vec<Segment>, String> {
    read_inner(path, ReadMode::Trusted)
}

/// Full background integrity scrub of `path` using a temporary `Mmap` that is
/// unmapped immediately on return (keeping the live process working set small).
pub(super) fn verify_file(path: &Path) -> Result<(), String> {
    let _segments = read_inner(path, ReadMode::Verify)?;
    Ok(())
}

fn read_inner(path: &Path, mode: ReadMode) -> Result<Vec<Segment>, String> {
    let mut input = MmapIn::open(path, mode)?;
    if input.take(8)? != MAGIC {
        return Err("not a file index".into());
    }
    let version = u32::from_le_bytes(input.take(4)?.try_into().unwrap());
    if version != VERSION {
        return Err("an unknown file index version".into());
    }
    let reserved = u32::from_le_bytes(input.take(4)?.try_into().unwrap());
    if reserved != 0 {
        return Err("invalid file index header".into());
    }
    let header = input.bytes_slice()?;
    let count = u32::from_le_bytes(
        header
            .try_into()
            .map_err(|_| "the header has a wrong length".to_string())?,
    );
    if count > MAX_VOLUMES {
        return Err("too many volumes in file index".into());
    }

    let mut raw_segments: Vec<(VolumeMeta, Base)> = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let meta = parse_meta(input.bytes_slice()?)?;
        let base = Base {
            len_offsets: input.len_offsets()?,
            names_text: input.text_buf()?,
            names_ends: input.u32_buf()?,
            names_masks: input.u32_buf()?,
            names_heads: input.u32_buf()?,
            variants_text: input.text_buf()?,
            variants_ends: input.u32_buf()?,
            variants_lower: input.u32_buf()?,
            parent: input.u32_buf()?,
            display: input.u32_buf()?,
            flags: input.u16_buf()?,
            seq: input.u16_buf()?,
            next: input.u32_buf()?,
            record_keys: input.u32_buf()?,
            record_vals: input.u32_buf()?,
        };
        raw_segments.push((meta, base));
    }
    if input.bytes_slice()? != TRAILER {
        return Err("the trailer is wrong".into());
    }
    if input.pos != input.mmap.len() {
        return Err("the file has bytes after the trailer".into());
    }

    let verify = mode == ReadMode::Verify;
    let mut segments = Vec::with_capacity(raw_segments.len());
    for (meta, base) in raw_segments {
        segments.push(Segment::from_base(0, meta, base, verify)?);
    }
    Ok(segments)
}
