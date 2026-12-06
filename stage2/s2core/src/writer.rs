//! Streaming segment writer.

use crate::codec::{put_list, Ef};
use crate::{
    Error, Kind, Result, BLOCK_BITS, BLOCK_GRAMS, CAP_ALL, CAP_SIZE, HEADER_CRC_AT, HEADER_LEN,
    MAGIC, SECTION_FILE_IDS, SECTION_SIZES, SECTION_TABLE_AT, VERSION,
};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

/// One row of the file-id map and the size column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// The file's id in the catalog outside the segment.
    pub catalog_id: u64,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Clone, Copy, Default)]
struct Span {
    offset: u64,
    len: u64,
    crc: u32,
}

/// A buffered file that tracks the checksum and extent of the section being written.
struct Sink {
    file: BufWriter<File>,
    pos: u64,
    start: u64,
    crc: u32,
}

impl Sink {
    fn create(path: &Path) -> io::Result<Self> {
        let file = BufWriter::with_capacity(1 << 20, File::create(path)?);
        Ok(Self { file, pos: 0, start: 0, crc: 0 })
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.crc = crc32c::crc32c_append(self.crc, bytes);
        self.pos += bytes.len() as u64;
        Ok(())
    }

    /// Offset of the next byte within the current section.
    fn offset(&self) -> u64 {
        self.pos - self.start
    }

    /// Closes the current section and starts the next one.
    fn end_section(&mut self) -> Span {
        let span = Span { offset: self.start, len: self.offset(), crc: self.crc };
        self.start = self.pos;
        self.crc = 0;
        span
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
    fn flush(&mut self, out: &mut Sink) -> io::Result<u64> {
        let offset = out.offset();
        for word in self.bitmap.iter().chain(&self.children) {
            out.write(&word.to_le_bytes())?;
        }
        *self = Self::new();
        Ok(offset)
    }
}

/// Builds one gram kind's directory from (gram, posting offset) pairs in gram order.
struct Directory {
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
    fn new() -> Self {
        Self {
            root: Node::new(),
            mid: Node::new(),
            block: 0,
            slots: Vec::new(),
            offsets: Vec::new(),
            encoded: Vec::new(),
        }
    }

    fn add(&mut self, gram: u32, offset: u64, out: &mut Sink) -> io::Result<()> {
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

    fn flush_block(&mut self, out: &mut Sink) -> io::Result<()> {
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

    fn flush_mid(&mut self, out: &mut Sink) -> io::Result<()> {
        if !self.mid.children.is_empty() {
            let offset = self.mid.flush(out)?;
            self.root.add(self.block >> 10, offset);
        }
        Ok(())
    }

    fn finish(&mut self, out: &mut Sink) -> io::Result<()> {
        self.flush_block(out)?;
        self.flush_mid(out)?;
        let root = self.root.flush(out)?;
        self.block = 0;
        out.write(&root.to_le_bytes())
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(path);
    name.push(suffix);
    name.into()
}

/// Writes a segment from posting lists that arrive already sorted.
///
/// The file table is given up front. Lists are then pushed one gram at a
/// time: all g4 grams, then all w4, then all g3, each kind in ascending gram
/// order, so a builder can feed the writer one sorted partition after another
/// without holding more than a list. Nothing appears at the final path until
/// [`finish`](Self::finish), which publishes the synced file with a hard link
/// and so never replaces an existing segment.
pub struct SegmentWriter {
    path: PathBuf,
    tmp: PathBuf,
    spool_path: PathBuf,
    out: Sink,
    /// Directories are spooled beside the output and appended at the end.
    spool: Sink,
    caps: u32,
    files: u64,
    spans: [Span; 8],
    kind: Kind,
    last_gram: Option<u32>,
    directory: Directory,
    encoded: Vec<u8>,
}

impl SegmentWriter {
    pub fn create(path: &Path, caps: u32, files: &[FileEntry]) -> Result<Self> {
        if caps & !CAP_ALL != 0 {
            return Err(Error::UnknownCapabilities(caps & !CAP_ALL));
        }
        if u32::try_from(files.len()).is_err() {
            return Err(Error::Invalid("too many files for one segment"));
        }
        if path.try_exists()? {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        let (tmp, spool_path) = (with_suffix(path, ".tmp"), with_suffix(path, ".dir.tmp"));
        let mut out = Sink::create(&tmp)?;
        let spool = Sink::create(&spool_path)?;
        let mut spans = [Span::default(); 8];
        out.write(&[0; HEADER_LEN])?;
        out.end_section();
        if caps & CAP_SIZE != 0 {
            for file in files {
                out.write(&file.size.to_le_bytes())?;
            }
            spans[SECTION_SIZES] = out.end_section();
        }
        for file in files {
            out.write(&file.catalog_id.to_le_bytes())?;
            out.write(&file.sha256)?;
        }
        spans[SECTION_FILE_IDS] = out.end_section();
        Ok(Self {
            path: path.into(),
            tmp,
            spool_path,
            out,
            spool,
            caps,
            files: files.len() as u64,
            spans,
            kind: Kind::G4,
            last_gram: None,
            directory: Directory::new(),
            encoded: Vec::new(),
        })
    }

    /// Adds the posting list of `gram`: non-empty, strictly ascending file ids.
    pub fn push(&mut self, kind: Kind, gram: u32, ids: &[u32]) -> Result<()> {
        if self.caps & kind.cap() == 0 {
            return Err(Error::MissingCapability(kind.name()));
        }
        if kind < self.kind || (kind == self.kind && self.last_gram.is_some_and(|g| g >= gram)) {
            return Err(Error::Invalid("grams out of order"));
        }
        if kind == Kind::G3 && gram >> 24 != 0 {
            return Err(Error::Invalid("g3 gram wider than 24 bits"));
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
        self.out.write(&self.encoded)?;
        Ok(())
    }

    fn end_kind(&mut self) -> io::Result<()> {
        if self.caps & self.kind.cap() != 0 {
            self.directory.finish(&mut self.spool)?;
            self.spans[self.kind.postings_section()] = self.out.end_section();
            self.spans[self.kind.directory_section()] = self.spool.end_section();
        }
        self.last_gram = None;
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        for kind in Kind::ALL {
            if kind >= self.kind {
                self.kind = kind;
                self.end_kind()?;
            }
        }
        let directories = self.out.pos;
        self.spool.file.flush()?;
        drop(self.spool);
        io::copy(&mut File::open(&self.spool_path)?, &mut self.out.file)?;
        self.out.file.write_all(&MAGIC)?;
        let mut file = self.out.file.into_inner().map_err(io::Error::from)?;
        let len = file.stream_position()?;

        let mut header = [0; HEADER_LEN];
        header[..8].copy_from_slice(&MAGIC);
        header[8..10].copy_from_slice(&VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&self.caps.to_le_bytes());
        header[16..24].copy_from_slice(&self.files.to_le_bytes());
        header[24..32].copy_from_slice(&len.to_le_bytes());
        for (i, span) in self.spans.iter().enumerate() {
            let is_directory = i < SECTION_SIZES && i % 2 == 1 && span.len != 0;
            let offset = span.offset + if is_directory { directories } else { 0 };
            let entry = &mut header[SECTION_TABLE_AT + 24 * i..][..24];
            entry[..8].copy_from_slice(&offset.to_le_bytes());
            entry[8..16].copy_from_slice(&span.len.to_le_bytes());
            entry[16..20].copy_from_slice(&span.crc.to_le_bytes());
        }
        let crc = crc32c::crc32c(&header[..HEADER_CRC_AT]);
        header[HEADER_CRC_AT..][..4].copy_from_slice(&crc.to_le_bytes());
        file.rewind()?;
        file.write_all(&header)?;
        file.sync_all()?;

        fs::hard_link(&self.tmp, &self.path)?;
        fs::remove_file(&self.tmp)?;
        fs::remove_file(&self.spool_path)?;
        let parent = self.path.parent().filter(|p| !p.as_os_str().is_empty());
        File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
        Ok(())
    }
}
