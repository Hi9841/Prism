//! The file of a file index: the arrays of each volume, mapped as they are
//! (format v7). All numbers are little-endian.
//!
//! ```text
//! header (40 bytes): magic "PRISMIDX" | version (u32 = 7) | 0 (u32) | id (u64)
//!                    | table offset (u64) | table length (u32) | table crc32 (u32)
//! sections: the arrays, each one at a multiple of 8
//! table: volume count (u32), then per volume: its meta data, counts, widths and
//!        small tables, then offset (u64), length (u64) and crc32 (u32) of each section
//! ```
//!
//! A load checks the header, the table and the length of every section: a few
//! KB. The payload is checked later, in the background (`verify_file`), so all
//! reads of it stay in bounds whatever it holds.
//!
//! `v6` reads the format of Prism 1.1.0. Older files are built again.

#[cfg(not(target_endian = "little"))]
compile_error!("the file index needs a little-endian target");

mod v6;

use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use memmap2::Mmap;

use super::store::{
    Base, Buf, ExactNames, NamePool, Packed, RankBits, RecordMap, Small, Symbols, VolumeBackend, VolumeMeta,
    LEN_BUCKETS, MAX_KINDS, SYMBOL_BYTES,
};

const MAGIC: &[u8; 8] = b"PRISMIDX";
const VERSION: u32 = 7;
const HEADER_BYTES: usize = 40;
const MAX_VOLUMES: u32 = 256;
const WRITE_BUFFER_BYTES: usize = 1 << 18;
const READ_BUFFER_BYTES: usize = 1 << 18;

/// The arrays of a base, in file order.
fn sections(base: &Base) -> [&[u8]; 18] {
    [
        base.names.blocks.as_bytes(),
        base.names.data.as_bytes(),
        base.names.long_lens.as_bytes(),
        base.filter.as_bytes(),
        base.exact.cased.words.as_bytes(),
        base.exact.capitals.as_bytes(),
        base.exact.odd_names.as_bytes(),
        base.exact.odd_offsets.as_bytes(),
        base.exact.odd_data.as_bytes(),
        base.starts.words.as_bytes(),
        base.first_entries.as_bytes(),
        base.parents.bytes.as_bytes(),
        base.kinds.bytes.as_bytes(),
        base.seqs.packed.bytes.as_bytes(),
        base.seqs.large_at.as_bytes(),
        base.seqs.large.as_bytes(),
        base.records.pages.as_bytes(),
        base.records.entries.bytes.as_bytes(),
    ]
}

/// The arrays of a mapped base still have the checksums of the file.
pub(super) fn is_intact(base: &Base) -> bool {
    base.crcs.is_empty() || sections(base).iter().zip(&base.crcs).all(|(section, &crc)| crc32fast::hash(section) == crc)
}

// ---------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------

fn put_u32(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_u32(out, text.len());
    out.extend_from_slice(text.as_bytes());
}

fn put_meta(out: &mut Vec<u8>, meta: &VolumeMeta) {
    put_text(out, &meta.volume_id);
    put_text(out, &meta.mount_path);
    out.extend_from_slice(&meta.root_record.to_le_bytes());
    out.push(match meta.backend {
        VolumeBackend::Journal => 0,
        VolumeBackend::Walk => 1,
    });
    out.extend_from_slice(&meta.journal_id.to_le_bytes());
    out.extend_from_slice(&meta.next_usn.to_le_bytes());
    out.extend_from_slice(&meta.exclusions.to_le_bytes());
}

fn put_counts(out: &mut Vec<u8>, base: &Base) {
    for number in [
        base.names.count,
        base.names.trained_on as usize,
        base.parents.len(),
        base.parents.width() as usize,
        base.kinds.width() as usize,
        base.seqs.packed.width() as usize,
        base.records.entries.len(),
        base.records.entries.width() as usize,
        base.flags.len(),
    ] {
        put_u32(out, number);
    }
    out.extend(base.flags.iter().flat_map(|flags| flags.to_le_bytes()));
    out.extend(base.names.len_offsets.iter().flat_map(|first| first.to_le_bytes()));
    out.extend(base.exact.cased_before.iter().flat_map(|count| count.to_le_bytes()));
    out.extend(base.names.symbols.to_bytes());
}

/// Writes the volumes to a new file at `path` and flushes it to the disk.
/// Returns its length.
pub(super) fn write(path: &Path, id: u64, volumes: &[(&VolumeMeta, &Base)]) -> Result<u64, String> {
    let failed = |error: std::io::Error| format!("write the snapshot: {error}");
    let mut out = BufWriter::with_capacity(WRITE_BUFFER_BYTES, File::create(path).map_err(failed)?);
    out.write_all(&[0; HEADER_BYTES]).map_err(failed)?;
    let mut position = HEADER_BYTES as u64;
    let mut table = Vec::new();
    put_u32(&mut table, volumes.len());
    for (meta, base) in volumes {
        put_meta(&mut table, meta);
        put_counts(&mut table, base);
        for section in sections(base) {
            table.extend_from_slice(&position.to_le_bytes());
            table.extend_from_slice(&(section.len() as u64).to_le_bytes());
            table.extend_from_slice(&crc32fast::hash(section).to_le_bytes());
            let pad = section.len().next_multiple_of(8) - section.len();
            out.write_all(section).map_err(failed)?;
            out.write_all(&[0; 8][..pad]).map_err(failed)?;
            position += (section.len() + pad) as u64;
        }
    }
    out.write_all(&table).map_err(failed)?;

    let mut header = Vec::with_capacity(HEADER_BYTES);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&VERSION.to_le_bytes());
    header.extend_from_slice(&[0; 4]);
    header.extend_from_slice(&id.to_le_bytes());
    header.extend_from_slice(&position.to_le_bytes());
    put_u32(&mut header, table.len());
    header.extend_from_slice(&crc32fast::hash(&table).to_le_bytes());
    out.seek(SeekFrom::Start(0)).map_err(failed)?;
    out.write_all(&header).map_err(failed)?;
    out.into_inner().map_err(|error| failed(error.into_error()))?.sync_all().map_err(failed)?;
    Ok(position + table.len() as u64)
}

// ---------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------

/// A cursor over bytes that were checked with their crc32.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let (head, tail) = self.0.split_at_checked(count).ok_or("a table is too short")?;
        self.0 = tail;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        self.take(N)?.try_into().map_err(|_| "a table is too short".to_string())
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn size(&mut self) -> Result<usize, String> {
        Ok(self.u32()? as usize)
    }

    fn offsets(&mut self) -> Result<[u32; LEN_BUCKETS], String> {
        let mut out = [0; LEN_BUCKETS];
        for slot in &mut out {
            *slot = self.u32()?;
        }
        Ok(out)
    }

    fn text(&mut self) -> Result<String, String> {
        let length = self.size()?;
        String::from_utf8(self.take(length)?.to_vec()).map_err(|_| "a text is not UTF-8".to_string())
    }

    fn meta(&mut self) -> Result<VolumeMeta, String> {
        Ok(VolumeMeta {
            volume_id: self.text()?,
            mount_path: self.text()?,
            root_record: self.u64()?,
            backend: match self.array()? {
                [0] => VolumeBackend::Journal,
                [1] => VolumeBackend::Walk,
                _ => return Err("an unknown volume backend".into()),
            },
            journal_id: self.u64()?,
            next_usn: self.u64()? as i64,
            exclusions: self.u64()?,
        })
    }
}

/// A snapshot file: its id and its volumes.
pub(super) struct Snapshot {
    /// 0 for a converted file: no change log can belong to it.
    pub(super) id: u64,
    pub(super) volumes: Vec<(VolumeMeta, Base)>,
}

fn map(file: &File) -> Result<Arc<Mmap>, String> {
    // SAFETY: Prism never changes a snapshot file after it is published: a
    // save writes a new one.
    let mmap = unsafe { Mmap::map(file) }.map_err(|error| format!("map the snapshot: {error}"))?;
    Ok(Arc::new(mmap))
}

fn open(path: &Path) -> Result<File, String> {
    File::open(path).map_err(|error| error.to_string())
}

/// The crc32 of a part of a file, read without the map: a bad sector is an
/// error here. Through the map it ends the process.
fn crc_of(file: &File, mut offset: u64, mut length: u64) -> Result<u32, String> {
    let mut buffer = vec![0; READ_BUFFER_BYTES.min(length as usize)];
    let mut crc = crc32fast::Hasher::new();
    while length > 0 {
        let wanted = buffer.len().min(length as usize);
        let read = file.seek_read(&mut buffer[..wanted], offset).map_err(|error| format!("read the snapshot: {error}"))?;
        if read == 0 {
            return Err("the file is truncated".into());
        }
        crc.update(&buffer[..read]);
        (offset, length) = (offset + read as u64, length - read as u64);
    }
    Ok(crc.finalize())
}

fn version_of(mmap: &Mmap) -> Result<u32, String> {
    let mut header = Cursor(mmap);
    if header.take(8).ok() != Some(MAGIC) {
        return Err("not a file index".into());
    }
    header.u32()
}

/// Maps a snapshot. It checks the table only (see the module text). A v6 file
/// is checked and converted: its arrays are then private memory.
pub(super) fn read(path: &Path) -> Result<Snapshot, String> {
    let file = open(path)?;
    let mmap = map(&file)?;
    match version_of(&mmap)? {
        VERSION => read_v7(&mmap, None),
        6 => {
            // The conversion reads all of it through the map.
            crc_of(&file, 0, mmap.len() as u64)?;
            v6::convert(&mmap)
        }
        _ => Err("an unknown file index version".into()),
    }
}

/// Reads the whole file and checks it, with a mapping of its own.
pub(super) fn verify_file(path: &Path) -> Result<(), String> {
    let file = open(path)?;
    let mmap = map(&file)?;
    if version_of(&mmap)? == 6 {
        // `read` checked it when it converted it.
        return Ok(());
    }
    for (meta, base) in read_v7(&mmap, Some(&file))?.volumes {
        base.verify(meta.root_record)?;
    }
    Ok(())
}

/// The sections of one volume, in file order.
struct Sections<'a, 't> {
    table: &'a mut Cursor<'t>,
    mmap: &'a Arc<Mmap>,
    /// The sections end here.
    end: usize,
    /// The file, to check the checksums.
    check: Option<&'a File>,
    crcs: Vec<u32>,
}

impl Sections<'_, '_> {
    fn next<T: super::store::Plain>(&mut self) -> Result<Buf<T>, String> {
        let (offset, length, crc) = (self.table.u64()?, self.table.u64()?, self.table.u32()?);
        let offset = usize::try_from(offset).map_err(|_| "a section is outside the file")?;
        let length = usize::try_from(length).map_err(|_| "a section is outside the file")?;
        let end = offset.checked_add(length).filter(|&end| end <= self.end);
        let end = end.ok_or("a section is outside the file")?;
        if let Some(file) = self.check {
            if crc_of(file, offset as u64, (end - offset) as u64)? != crc {
                return Err("a checksum does not match".into());
            }
        }
        self.crcs.push(crc);
        Buf::mapped(self.mmap, offset, length)
    }
}

fn read_v7(mmap: &Arc<Mmap>, check: Option<&File>) -> Result<Snapshot, String> {
    let mut header = Cursor(mmap.get(12..HEADER_BYTES).ok_or("the file is truncated")?);
    let (reserved, id, offset) = (header.u32()?, header.u64()?, header.u64()?);
    let (length, crc) = (header.size()?, header.u32()?);
    let offset = usize::try_from(offset).map_err(|_| "the file is truncated")?;
    if reserved != 0 || offset.checked_add(length) != Some(mmap.len()) {
        return Err("the file is truncated".into());
    }
    let table = mmap.get(offset..).ok_or("the file is truncated")?;
    if crc32fast::hash(table) != crc {
        return Err("the table has a wrong checksum".into());
    }
    let mut table = Cursor(table);
    let count = table.u32()?;
    if count > MAX_VOLUMES {
        return Err("too many volumes in the file index".into());
    }
    let mut volumes = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let meta = table.meta()?;
        let base = read_base(&mut table, mmap, offset, check)?;
        base.check()?;
        volumes.push((meta, base));
    }
    if !table.0.is_empty() {
        return Err("the table is too long".into());
    }
    Ok(Snapshot { id, volumes })
}

fn read_base(table: &mut Cursor<'_>, mmap: &Arc<Mmap>, end: usize, check: Option<&File>) -> Result<Base, String> {
    let (names, trained_on) = (table.size()?, table.u32()?);
    let (entries, parent_width) = (table.size()?, table.u32()?);
    let (kind_width, seq_width) = (table.u32()?, table.u32()?);
    let (records, record_width) = (table.size()?, table.u32()?);
    let kinds = table.size()?;
    if kinds > MAX_KINDS {
        return Err("the flag table is wrong".into());
    }
    let flags = table.take(2 * kinds)?.as_chunks::<2>().0.iter().map(|&flags| u16::from_le_bytes(flags)).collect();
    let (len_offsets, cased_before) = (table.offsets()?, table.offsets()?);
    let symbols = Symbols::from_bytes(table.take(SYMBOL_BYTES)?).ok_or("the symbol table is wrong")?;
    let mut sections = Sections { table, mmap, end, check, crcs: Vec::new() };
    // The order of `sections()`: the fields of a struct are read in the order
    // that they are written here.
    Ok(Base {
        names: NamePool {
            len_offsets,
            count: names,
            symbols,
            trained_on,
            blocks: sections.next()?,
            data: sections.next()?,
            long_lens: sections.next()?,
        },
        filter: sections.next()?,
        exact: {
            let cased = RankBits::new(sections.next()?, names)?;
            let capitals = sections.next()?;
            ExactNames::new(cased, capitals, cased_before, sections.next()?, sections.next()?, sections.next()?)?
        },
        starts: RankBits::new(sections.next()?, entries)?,
        first_entries: sections.next()?,
        parents: Packed::new(sections.next()?, parent_width, entries)?,
        kinds: Packed::new(sections.next()?, kind_width, entries)?,
        flags,
        seqs: {
            let packed = Packed::new(sections.next()?, seq_width, entries)?;
            Small::new(packed, sections.next()?, sections.next()?)?
        },
        records: {
            let pages = sections.next()?;
            RecordMap::new(pages, Packed::new(sections.next()?, record_width, records)?)?
        },
        crcs: sections.crcs,
    })
}
