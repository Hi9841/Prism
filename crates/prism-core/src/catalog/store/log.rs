//! The change log beside a snapshot: what changed after it was written.
//!
//! A save with few changes adds one frame per volume to the log. A start maps
//! the snapshot and applies the frames. Layout (little-endian):
//!
//! ```text
//! header:  magic "PRISMLOG" | version (u32) | 0 (u32) | snapshot id (u64)
//! frame:   payload length (u32) | crc32 of the payload (u32) | payload
//! payload: volume number (u32) | journal id (u64) | next usn (i64) | changes
//! ```
//!
//! A frame holds the changes and the journal cursor that belongs to them. So
//! every prefix of the log is a good state: the reader stops at the first
//! frame that is torn or wrong, and the journal gives the changes after it.
//! For the same reason a frame needs no flush to the disk. The snapshot id
//! ties the log to one file: a log of another one is ignored.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::{FsChange, FsNode};

const MAGIC: &[u8; 8] = b"PRISMLOG";
const VERSION: u32 = 1;
const HEADER_BYTES: usize = 24;
const FRAME_BYTES: usize = 8;
/// The fields of a payload before its changes.
const PAYLOAD_FIELDS: usize = 20;
/// A log is much shorter than this (see `persist::MAX_LOG_BYTES`).
const MAX_READ: u64 = 64 << 20;

const REMOVE: u8 = 0;
const UPSERT: u8 = 1;
const IS_DIR: u8 = 1 << 1;
const EXCLUDED: u8 = 1 << 2;
const LINK: u8 = 1 << 3;

fn put_number(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn take_number(input: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = input.split_first()?;
        *input = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

pub(super) fn put_change(out: &mut Vec<u8>, change: &FsChange) {
    match change {
        FsChange::Remove { record, seq } => {
            out.push(REMOVE);
            put_number(out, *record);
            put_number(out, u64::from(*seq));
        }
        FsChange::Upsert(node) => {
            let bit = |set: bool, bit: u8| if set { bit } else { 0 };
            out.push(UPSERT | bit(node.is_dir, IS_DIR) | bit(node.excluded, EXCLUDED) | bit(node.link, LINK));
            put_number(out, node.record);
            put_number(out, u64::from(node.seq));
            put_number(out, node.parent_record);
            put_number(out, node.name.len() as u64);
            out.extend_from_slice(node.name.as_bytes());
        }
    }
}

/// The next change of `input`. `None` at the end, or for bad data.
pub(super) fn take_change(input: &mut &[u8]) -> Option<FsChange> {
    let (&kind, rest) = input.split_first()?;
    *input = rest;
    let record = take_number(input)?;
    let seq = u16::try_from(take_number(input)?).ok()?;
    if kind == REMOVE {
        return Some(FsChange::Remove { record, seq });
    }
    if kind & UPSERT == 0 {
        return None;
    }
    let parent_record = take_number(input)?;
    let length = usize::try_from(take_number(input)?).ok()?;
    let (name, rest) = input.split_at_checked(length)?;
    *input = rest;
    Some(FsChange::Upsert(FsNode {
        record,
        seq,
        parent_record,
        name: std::str::from_utf8(name).ok()?.to_owned(),
        is_dir: kind & IS_DIR != 0,
        excluded: kind & EXCLUDED != 0,
        link: kind & LINK != 0,
    }))
}

/// Changes of one volume, and the journal cursor after them.
pub(super) struct Frame<'a> {
    pub(super) volume: u32,
    pub(super) journal_id: u64,
    pub(super) next_usn: i64,
    /// Read them with `take_change`.
    pub(super) changes: &'a [u8],
}

impl<'a> Frame<'a> {
    pub(super) fn put(&self, out: &mut Vec<u8>) {
        let start = out.len();
        out.resize(start + FRAME_BYTES, 0);
        out.extend(self.volume.to_le_bytes());
        out.extend(self.journal_id.to_le_bytes());
        out.extend(self.next_usn.to_le_bytes());
        out.extend_from_slice(self.changes);
        let payload = &out[start + FRAME_BYTES..];
        let (length, crc) = (payload.len() as u32, crc32fast::hash(payload));
        out[start..start + 4].copy_from_slice(&length.to_le_bytes());
        out[start + 4..start + 8].copy_from_slice(&crc.to_le_bytes());
    }

    /// The next frame of `input`; `None` when it is torn or wrong.
    fn take(input: &mut &'a [u8]) -> Option<Self> {
        let (length, rest) = input.split_first_chunk::<4>()?;
        let (crc, rest) = rest.split_first_chunk::<4>()?;
        let (payload, rest) = rest.split_at_checked(u32::from_le_bytes(*length) as usize)?;
        if payload.len() < PAYLOAD_FIELDS || crc32fast::hash(payload) != u32::from_le_bytes(*crc) {
            return None;
        }
        *input = rest;
        let (volume, payload) = payload.split_first_chunk()?;
        let (journal_id, payload) = payload.split_first_chunk()?;
        let (next_usn, changes) = payload.split_first_chunk()?;
        Some(Self {
            volume: u32::from_le_bytes(*volume),
            journal_id: u64::from_le_bytes(*journal_id),
            next_usn: i64::from_le_bytes(*next_usn),
            changes,
        })
    }
}

/// Every change of a frame. `None` when a part of it is not a change.
fn all_changes(mut input: &[u8]) -> Option<Vec<FsChange>> {
    let mut changes = Vec::new();
    while !input.is_empty() {
        changes.push(take_change(&mut input)?);
    }
    Some(changes)
}

/// Gives every good frame of the log of snapshot `id` to `apply`, with its
/// changes. Returns the length of the good part: 0 when there is no log for
/// this snapshot.
pub(super) fn read(path: &Path, id: u64, mut apply: impl FnMut(&Frame<'_>, &[FsChange])) -> u64 {
    let mut data = Vec::new();
    let opened = File::open(path).and_then(|file| file.take(MAX_READ).read_to_end(&mut data));
    let Some(mut rest) = opened.ok().and_then(|_| data.strip_prefix(&header(id)[..])) else {
        return 0;
    };
    let mut good = rest;
    while let Some(frame) = Frame::take(&mut rest) {
        let Some(changes) = all_changes(frame.changes) else { break };
        apply(&frame, &changes);
        good = rest;
    }
    (data.len() - good.len()) as u64
}

fn header(id: u64) -> [u8; HEADER_BYTES] {
    let mut header = [0; HEADER_BYTES];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&VERSION.to_le_bytes());
    header[16..].copy_from_slice(&id.to_le_bytes());
    header
}

/// Adds `frames` after the first `good` bytes of the log and cuts what was
/// there. Returns the new length. An error leaves the first `good` bytes.
pub(super) fn append(path: &Path, id: u64, good: u64, frames: &[u8]) -> Result<u64, String> {
    let failed = |error: std::io::Error| format!("write the change log: {error}");
    let mut file = OpenOptions::new().write(true).create(true).truncate(false).open(path).map_err(failed)?;
    if file.metadata().map_err(failed)?.len() < good {
        return Err("the change log is shorter than it was".into());
    }
    file.set_len(good).map_err(failed)?;
    file.seek(SeekFrom::Start(good)).map_err(failed)?;
    let mut length = good;
    if good == 0 {
        file.write_all(&header(id)).map_err(failed)?;
        length = HEADER_BYTES as u64;
    }
    file.write_all(frames).map_err(failed)?;
    Ok(length + frames.len() as u64)
}
