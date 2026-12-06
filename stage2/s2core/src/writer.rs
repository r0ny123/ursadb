//! Streaming segment writer.

use crate::codec::{put_list, Ef};
use crate::{
    header_len, Error, Kind, Result, BLOCK_BITS, BLOCK_GRAMS, CAP_ALL, CAP_SIZE, MAGIC,
    SECTION_FILE_IDS, SECTION_SIZES, SECTION_TABLE_AT, VERSION,
};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// One row of the file-id map and the size column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// The file's id in the catalog outside the segment.
    pub catalog_id: u64,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy)]
struct Span {
    offset: u64,
    len: u64,
    crc: u32,
}

/// Where directory bytes go: a file when writing, a comparison when verifying.
pub(crate) trait Out {
    /// Offset of the next byte within the current section.
    fn offset(&self) -> u64;
    fn write(&mut self, bytes: &[u8]) -> Result<()>;
}

/// A buffered file that tracks the checksum and extent of the section being written.
struct Sink {
    file: BufWriter<File>,
    pos: u64,
    start: u64,
    crc: u32,
}

impl Sink {
    /// Creates `path`, which must not exist, readable so it can be copied back.
    fn create(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).create_new(true).open(path)?;
        Ok(Self { file: BufWriter::with_capacity(1 << 20, file), pos: 0, start: 0, crc: 0 })
    }

    /// Closes the current section and starts the next one.
    fn end_section(&mut self) -> Span {
        let span = Span { offset: self.start, len: self.offset(), crc: self.crc };
        self.start = self.pos;
        self.crc = 0;
        span
    }

    /// Moves everything written so far to the end of `out` and empties this file.
    fn drain_into(&mut self, out: &mut Sink) -> io::Result<()> {
        self.file.flush()?;
        let file = self.file.get_mut();
        file.rewind()?;
        out.pos += io::copy(file, &mut out.file)?;
        out.end_section();
        file.set_len(0)?;
        file.rewind()
    }
}

impl Out for Sink {
    fn offset(&self) -> u64 {
        self.pos - self.start
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.file.write_all(bytes)?;
        self.crc = crc32c::crc32c_append(self.crc, bytes);
        self.pos += bytes.len() as u64;
        Ok(())
    }
}

/// A directory node under construction: 1024 slots, filled in ascending order.
struct Node {
    bitmap: [u64; 16],
    children: Vec<u64>,
}

impl Node {
    fn new() -> Self {
        Self { bitmap: [0; 16], children: Vec::new() }
    }

    fn add(&mut self, slot: u32, offset: u64) {
        self.bitmap[slot as usize / 64] |= 1 << (slot % 64);
        self.children.push(offset);
    }

    /// Writes the node, empties it and returns where it went.
    fn flush(&mut self, out: &mut impl Out) -> Result<u64> {
        let offset = out.offset();
        for word in self.bitmap.iter().chain(&self.children) {
            out.write(&word.to_le_bytes())?;
        }
        *self = Self::new();
        Ok(offset)
    }
}

/// Builds one gram kind's directory from (gram, posting offset) pairs in gram order.
pub(crate) struct Directory {
    root: Node,
    mid: Node,
    /// The gram's top 20 bits for the block being filled.
    block: u32,
    /// The low 12 bits and the posting offset of each gram in it.
    slots: Vec<u16>,
    offsets: Vec<u64>,
    encoded: Vec<u8>,
}

impl Directory {
    pub(crate) fn new() -> Self {
        Self {
            root: Node::new(),
            mid: Node::new(),
            block: 0,
            slots: Vec::new(),
            offsets: Vec::new(),
            encoded: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, gram: u32, offset: u64, out: &mut impl Out) -> Result<()> {
        let block = gram >> BLOCK_BITS;
        if block != self.block {
            self.flush_block(out)?;
            if block >> 10 != self.block >> 10 {
                self.flush_mid(out)?;
            }
            self.block = block;
        }
        self.slots.push((gram as usize % BLOCK_GRAMS) as u16);
        self.offsets.push(offset);
        Ok(())
    }

    fn flush_block(&mut self, out: &mut impl Out) -> Result<()> {
        let (Some(&base), Some(&last)) = (self.offsets.first(), self.offsets.last()) else {
            return Ok(());
        };
        let count = self.slots.len();
        let grams = Ef::new(count, BLOCK_GRAMS as u64);
        let bitmap = grams.byte_len() > BLOCK_GRAMS / 8;
        let offsets = Ef::new(count, last - base + 1);
        self.encoded.clear();
        self.encoded.extend(base.to_le_bytes());
        self.encoded.extend((count as u16).to_le_bytes());
        self.encoded.extend([u8::from(bitmap), offsets.low_bits as u8]);
        self.encoded.extend((offsets.high_bytes as u16).to_le_bytes());
        if bitmap {
            let start = self.encoded.len();
            self.encoded.resize(start + BLOCK_GRAMS / 8, 0);
            for &slot in &self.slots {
                self.encoded[start + slot as usize / 8] |= 1 << (slot % 8);
            }
        } else {
            grams.encode(&mut self.encoded, self.slots.iter().map(|&slot| u64::from(slot)));
        }
        offsets.encode(&mut self.encoded, self.offsets.iter().map(|offset| offset - base));
        self.mid.add(self.block & 1023, out.offset());
        out.write(&self.encoded)?;
        self.slots.clear();
        self.offsets.clear();
        Ok(())
    }

    fn flush_mid(&mut self, out: &mut impl Out) -> Result<()> {
        if !self.mid.children.is_empty() {
            let offset = self.mid.flush(out)?;
            self.root.add(self.block >> 10, offset);
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self, out: &mut impl Out) -> Result<()> {
        self.flush_block(out)?;
        self.flush_mid(out)?;
        let root = self.root.flush(out)?;
        self.block = 0;
        out.write(&root.to_le_bytes())
    }
}

/// `path` with a suffix no other writer uses, ending in `.tmp`.
fn temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(path);
    name.push(format!(".{}-{nanos:08x}-{unique}.tmp", std::process::id()));
    name.into()
}

/// Writes a segment from posting lists that arrive already sorted.
///
/// Only the number of files is needed up front. Lists are then pushed one
/// gram at a time: all g4 grams, then all w4, then all g3, each kind in
/// ascending gram order, so a builder can feed the writer one sorted
/// partition after another. The file table is streamed in at
/// [`finish`](Self::finish). The writer holds one list and a few directory
/// nodes, whatever the size of the segment.
///
/// The segment is written to `<path>.<unique>.tmp` and appears at `path` only
/// when `finish` succeeds: the synced file is published with a hard link, so
/// an existing segment is never replaced and concurrent writers cannot
/// damage each other. (This needs a filesystem with hard links.) The
/// temporary file is removed when the writer is dropped; only a killed
/// process leaves one behind.
pub struct SegmentWriter {
    path: PathBuf,
    tmp: PathBuf,
    out: Sink,
    /// Holds the directories, then the size column, until they can be
    /// appended to `out`. It is unlinked as soon as it is created.
    spool: Sink,
    caps: u32,
    files: u64,
    /// The finished sections, by section id.
    spans: Vec<(usize, Span)>,
    kind: Kind,
    last_gram: Option<u32>,
    directory: Directory,
    encoded: Vec<u8>,
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

impl SegmentWriter {
    /// Starts a segment for `file_count` files with the capabilities `caps`.
    pub fn create(path: &Path, caps: u32, file_count: u32) -> Result<Self> {
        if caps & !CAP_ALL != 0 {
            return Err(Error::UnknownCapabilities(caps & !CAP_ALL));
        }
        if path.try_exists()? {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        let spool_path = temp_path(path);
        let spool = Sink::create(&spool_path)?;
        fs::remove_file(&spool_path)?;
        let tmp = temp_path(path);
        let out = Sink::create(&tmp)?;
        let mut writer = Self {
            path: path.into(),
            tmp,
            out,
            spool,
            caps,
            files: u64::from(file_count),
            spans: Vec::new(),
            kind: Kind::G4,
            last_gram: None,
            directory: Directory::new(),
            encoded: Vec::new(),
        };
        // The header is written last; leave room for it.
        writer.out.write(&vec![0; header_len(writer.section_count())])?;
        writer.out.end_section();
        Ok(writer)
    }

    fn section_count(&self) -> usize {
        // File ids, the size column, and postings plus directory per gram kind.
        1 + (self.caps & CAP_SIZE).count_ones() as usize
            + 2 * (self.caps & !CAP_SIZE).count_ones() as usize
    }

    /// Adds the posting list of `gram`: non-empty, strictly ascending file ids.
    pub fn push(&mut self, kind: Kind, gram: u32, ids: &[u32]) -> Result<()> {
        if self.caps & kind.cap() == 0 {
            return Err(Error::MissingCapability(kind.name()));
        }
        if kind < self.kind || (kind == self.kind && self.last_gram.is_some_and(|g| g >= gram)) {
            return Err(Error::Invalid("grams out of order"));
        }
        if u64::from(gram) >> kind.key_bits() != 0 {
            return Err(Error::Invalid("gram wider than its kind's keys"));
        }
        let ascending = ids.windows(2).all(|pair| pair[0] < pair[1]);
        if !ascending || ids.last().is_none_or(|&id| u64::from(id) >= self.files) {
            return Err(Error::Invalid("file ids empty, out of range or not ascending"));
        }
        while self.kind < kind {
            self.end_kind()?;
            self.kind = Kind::ALL[self.kind as usize + 1];
        }
        self.last_gram = Some(gram);
        self.directory.add(gram, self.out.offset(), &mut self.spool)?;
        self.encoded.clear();
        put_list(&mut self.encoded, ids, self.files);
        self.out.write(&self.encoded)
    }

    fn end_kind(&mut self) -> Result<()> {
        if self.caps & self.kind.cap() != 0 {
            self.directory.finish(&mut self.spool)?;
            self.spans.push((self.kind.postings_section(), self.out.end_section()));
            self.spans.push((self.kind.directory_section(), self.spool.end_section()));
        }
        self.last_gram = None;
        Ok(())
    }

    /// Writes the file table and publishes the segment. `files` must yield
    /// exactly the `file_count` given to [`create`](Self::create), in file-id
    /// order.
    pub fn finish(mut self, files: impl IntoIterator<Item = FileEntry>) -> Result<()> {
        for kind in Kind::ALL {
            if kind >= self.kind {
                self.kind = kind;
                self.end_kind()?;
            }
        }
        // Directories (the odd ids so far) were spooled at offsets from zero; they land here.
        let directories = self.out.pos;
        for (id, span) in &mut self.spans {
            if *id % 2 == 1 {
                span.offset += directories;
            }
        }
        self.spool.drain_into(&mut self.out)?;

        // File ids go straight out; the sizes wait in the spool and follow.
        let mut count = 0;
        for file in files {
            self.out.write(&file.catalog_id.to_le_bytes())?;
            self.out.write(&file.sha256)?;
            if self.caps & CAP_SIZE != 0 {
                self.spool.write(&file.size.to_le_bytes())?;
            }
            count += 1;
        }
        if count != self.files {
            return Err(Error::Invalid("file table length differs from the file count"));
        }
        self.spans.push((SECTION_FILE_IDS, self.out.end_section()));
        if self.caps & CAP_SIZE != 0 {
            let sizes = Span { offset: self.out.pos, ..self.spool.end_section() };
            self.spans.push((SECTION_SIZES, sizes));
            self.spool.drain_into(&mut self.out)?;
        }
        self.out.file.write_all(&MAGIC)?;
        self.out.file.flush()?;
        let len = self.out.pos + MAGIC.len() as u64;

        self.spans.sort_by_key(|&(id, _)| id);
        let mut header = Vec::with_capacity(header_len(self.spans.len()));
        header.extend(MAGIC);
        header.extend(VERSION.to_le_bytes());
        header.extend((self.spans.len() as u16).to_le_bytes());
        header.extend(self.caps.to_le_bytes());
        header.extend(self.files.to_le_bytes());
        header.extend(len.to_le_bytes());
        debug_assert_eq!(header.len(), SECTION_TABLE_AT);
        for (id, span) in &self.spans {
            header.extend((*id as u32).to_le_bytes());
            header.extend(span.crc.to_le_bytes());
            header.extend(span.offset.to_le_bytes());
            header.extend(span.len.to_le_bytes());
        }
        header.extend([0; 4]);
        header.extend(crc32c::crc32c(&header).to_le_bytes());
        let file = self.out.file.get_mut();
        file.rewind()?;
        file.write_all(&header)?;
        file.sync_all()?;

        fs::hard_link(&self.tmp, &self.path)?;
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty());
        File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Out for Vec<u8> {
        fn offset(&self) -> u64 {
            self.len() as u64
        }

        fn write(&mut self, bytes: &[u8]) -> Result<()> {
            self.extend(bytes);
            Ok(())
        }
    }

    /// Which gram coding a block uses is part of the format: the bitmap only
    /// when Elias-Fano is strictly larger than its 512 bytes.
    #[test]
    fn block_coding_ties_go_to_elias_fano() {
        for (grams, bitmap) in [(1024, false), (1025, true)] {
            assert_eq!(Ef::new(grams, 4096).byte_len() > 512, bitmap);
            let (mut directory, mut out) = (Directory::new(), Vec::new());
            for gram in 0..grams as u32 {
                directory.add(gram, 2 * u64::from(gram), &mut out).unwrap();
            }
            directory.finish(&mut out).unwrap();
            assert_eq!(out[8..11], [grams as u8, (grams >> 8) as u8, u8::from(bitmap)]);
        }
    }
}
