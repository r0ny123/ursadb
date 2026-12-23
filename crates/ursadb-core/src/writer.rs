//! Streaming segment writer.

use crate::codec::{put_list, Ef};
use crate::grams::PACKED;
use crate::{
    beside, entry_exists, header_len, Error, Kind, Result, Slice, UnitTable, BLOCK_BITS,
    BLOCK_GRAMS, CAP_ALL, CAP_PACKED, CAP_SIZE, CAP_SLICE, CAP_UNITS, MAGIC, PARTITION_BITS,
    SECTION_ENTRY_LEN, SECTION_FILE_IDS, SECTION_SIZES, SECTION_SLICE, SECTION_TABLE_AT,
    SECTION_UNITS, VERSION,
};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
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

/// Computes the CRC32C of `len` bytes starting at `offset` in `file`.
fn crc_file(file: &File, mut offset: u64, mut len: u64) -> io::Result<u32> {
    let mut buf = vec![0u8; (len as usize).min(1 << 20)];
    let mut crc = 0;
    while len > 0 {
        let chunk = (len as usize).min(buf.len());
        file.read_exact_at(&mut buf[..chunk], offset)?;
        crc = crc32c::crc32c_append(crc, &buf[..chunk]);
        offset += chunk as u64;
        len -= chunk as u64;
    }
    Ok(crc)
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

    /// Reopens a file cut back to the `pos` bytes a checkpoint covers,
    /// checking the partial section's checksum.
    fn reopen(path: &Path, [pos, start, crc]: [u64; 3]) -> Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        if file.metadata()?.len() < pos || start > pos {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "file shorter than its checkpoint",
            )
            .into());
        }
        if crc_file(&file, start, pos - start)? != crc as u32 {
            return Err(Error::Checksum("resumed section"));
        }
        file.set_len(pos)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Self { file: BufWriter::with_capacity(1 << 20, file), pos, start, crc: crc as u32 })
    }

    /// Makes everything written so far durable and returns what `reopen` needs.
    fn sync(&mut self) -> io::Result<[u64; 3]> {
        self.file.flush()?;
        self.file.get_ref().sync_data()?;
        Ok([self.pos, self.start, u64::from(self.crc)])
    }

    /// Closes the current section and starts the next one.
    fn end_section(&mut self) -> Span {
        let span = Span { offset: self.start, len: self.offset(), crc: self.crc };
        self.start = self.pos;
        self.crc = 0;
        span
    }

    /// Copies everything written from offset `from` on to the end of `out`.
    /// Nothing is removed here: a checkpoint may still need it.
    fn copy_into(&mut self, from: u64, out: &mut Sink) -> io::Result<()> {
        self.file.flush()?;
        let file = self.file.get_mut();
        file.seek(SeekFrom::Start(from))?;
        out.pos += io::copy(file, &mut out.file)?;
        out.end_section();
        Ok(())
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
        if self.slots.is_empty() {
            return Ok(());
        }
        self.encoded.clear();
        encode_block(&mut self.encoded, &self.slots, &self.offsets);
        self.mid.add(self.block & 1023, out.offset());
        out.write(&self.encoded)?;
        self.slots.clear();
        self.offsets.clear();
        Ok(())
    }

    /// Adds block `block`, encoded elsewhere, after the blocks before it.
    fn add_block(&mut self, block: u32, encoded: &[u8], out: &mut impl Out) -> Result<()> {
        self.flush_block(out)?;
        if block >> 10 != self.block >> 10 {
            self.flush_mid(out)?;
        }
        self.block = block;
        self.mid.add(block & 1023, out.offset());
        out.write(encoded)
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

/// Posting lists hold strictly ascending ids of the segment's files or units, at least one.
fn check_ids(ids: &[u32], universe: u64) -> Result<()> {
    let ascending = ids.windows(2).all(|pair| pair[0] < pair[1]);
    if !ascending || ids.last().is_none_or(|&id| u64::from(id) >= universe) {
        return Err(Error::Invalid("ids empty, out of range or not ascending"));
    }
    Ok(())
}

/// Encodes a directory block: the low 12 bits of its grams and, ascending,
/// their posting offsets.
fn encode_block(out: &mut Vec<u8>, slots: &[u16], offsets: &[u64]) {
    let (base, last) = (offsets[0], offsets[offsets.len() - 1]);
    let count = slots.len();
    let grams = Ef::new(count, BLOCK_GRAMS as u64);
    let bitmap = grams.byte_len() > BLOCK_GRAMS / 8;
    let offset_ef = Ef::new(count, last - base + 1);
    out.extend(base.to_le_bytes());
    out.extend((count as u16).to_le_bytes());
    out.extend([u8::from(bitmap), offset_ef.low_bits as u8]);
    out.extend((offset_ef.high_bytes as u16).to_le_bytes());
    if bitmap {
        let start = out.len();
        out.resize(start + BLOCK_GRAMS / 8, 0);
        for &slot in slots {
            out[start + slot as usize / 8] |= 1 << (slot % 8);
        }
    } else {
        grams.encode(out, slots.iter().map(|&slot| u64::from(slot)));
    }
    offset_ef.encode(out, offsets.iter().map(|offset| offset - base));
}

// A partition holds whole directory blocks.
const _: () = assert!(PARTITION_BITS + BLOCK_BITS <= 24);

/// The posting lists of one partition and their directory blocks, encoded
/// apart from the writer, so that several partitions can be encoded at once.
/// [`SegmentWriter::push_partition`] adds them.
pub(crate) struct Partition {
    files: u64,
    /// Grams pushed: the first and the last (valid iff `!lists.is_empty()`).
    first_gram: u32,
    last_gram: u32,
    lists: Vec<u8>,
    /// Finished blocks, their posting offsets counted from the partition's
    /// start; each block's number and where it ends.
    blocks: Vec<u8>,
    ends: Vec<(u32, usize)>,
    /// The block being filled.
    block: u32,
    slots: Vec<u16>,
    offsets: Vec<u64>,
    /// Lists moved out of memory, which come before those in `lists`.
    spill: Option<(File, PathBuf)>,
    spilled: u64,
}

impl Partition {
    /// Starts a partition of a segment whose lists hold ids below `files`.
    pub(crate) fn new(files: u64) -> Self {
        Self {
            files,
            first_gram: 0,
            last_gram: 0,
            lists: Vec::new(),
            blocks: Vec::new(),
            ends: Vec::new(),
            block: 0,
            slots: Vec::new(),
            offsets: Vec::new(),
            spill: None,
            spilled: 0,
        }
    }

    /// Whether no list was pushed yet.
    fn is_empty(&self) -> bool {
        self.spilled == 0 && self.lists.is_empty()
    }

    /// Bytes of lists held in memory.
    pub(crate) fn buffered_lists(&self) -> usize {
        self.lists.len()
    }

    /// Moves the lists buffered so far to the file at `path`, to be copied
    /// into the segment by [`SegmentWriter::push_partition`], which removes it.
    pub(crate) fn spill_to(&mut self, path: &Path) -> Result<()> {
        if self.spill.is_none() {
            let file =
                OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
            self.spill = Some((file, path.to_owned()));
        }
        let (file, _) = self.spill.as_ref().expect("opened above");
        file.write_all_at(&self.lists, self.spilled)?;
        self.spilled += self.lists.len() as u64;
        self.lists.clear();
        Ok(())
    }

    pub(crate) fn reset(&mut self, files: u64) {
        if let Some((_, path)) = self.spill.take() {
            drop(fs::remove_file(path));
        }
        self.spilled = 0;
        self.files = files;
        self.first_gram = 0;
        self.last_gram = 0;
        self.lists.clear();
        self.blocks.clear();
        self.ends.clear();
        self.block = 0;
        self.slots.clear();
        self.offsets.clear();
    }

    /// Adds the posting list of `gram`, as [`SegmentWriter::push`] does.
    #[cfg(test)]
    pub(crate) fn push(&mut self, gram: u32, ids: &[u32]) -> Result<()> {
        check_ids(ids, self.files)?;
        self.push_ascending(gram, ids)
    }

    /// Adds a non-empty, strictly ascending posting list of `gram`. The
    /// merge guarantees the order, so only the range is checked here.
    #[inline]
    pub(crate) fn push_ascending(&mut self, gram: u32, ids: &[u32]) -> Result<()> {
        debug_assert!(ids.is_sorted_by(|a, b| a < b));
        if ids.last().is_none_or(|&id| u64::from(id) >= self.files) {
            return Err(Error::Invalid("file ids empty or out of range"));
        }
        if self.is_empty() {
            self.first_gram = gram;
        } else if self.last_gram >= gram {
            return Err(Error::Invalid("grams out of order"));
        }
        self.last_gram = gram;
        if gram >> BLOCK_BITS != self.block {
            self.end_block();
            self.block = gram >> BLOCK_BITS;
        }
        self.slots.push((gram as usize % BLOCK_GRAMS) as u16);
        self.offsets.push(self.spilled + self.lists.len() as u64);
        put_list(&mut self.lists, ids, self.files);
        Ok(())
    }

    fn end_block(&mut self) {
        if !self.slots.is_empty() {
            encode_block(&mut self.blocks, &self.slots, &self.offsets);
            self.ends.push((self.block, self.blocks.len()));
            self.slots.clear();
            self.offsets.clear();
        }
    }
}

/// `path` with a suffix no other writer uses, ending in `.tmp`.
pub(crate) fn temp_path(path: &Path) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.subsec_nanos());
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut name = OsString::from(path);
    name.push(format!(".{}-{nanos:08x}-{unique}.tmp", std::process::id()));
    name.into()
}

/// The unpublished segment and the spool of a resumable writer.
pub(crate) fn part_paths(dir: &Path) -> [PathBuf; 2] {
    ["segment.part", "spool.part"].map(|name| dir.join(name))
}

/// Reads back the words of a checkpoint.
struct Words<'a>(std::slice::ChunksExact<'a, u8>);

impl Words<'_> {
    fn next(&mut self) -> Result<u64> {
        let word = self.0.next().ok_or(Error::Invalid("checkpoint cut short"))?;
        Ok(u64::from_le_bytes(word.try_into().unwrap()))
    }

    fn take<const N: usize>(&mut self) -> Result<[u64; N]> {
        let mut words = [0; N];
        for word in &mut words {
            *word = self.next()?;
        }
        Ok(words)
    }

    fn list(&mut self) -> Result<Vec<u64>> {
        (0..self.next()?).map(|_| self.next()).collect()
    }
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
/// temporary files are removed when the writer is dropped; only a killed
/// process leaves them behind.
///
/// A long build uses [`create_in`](Self::create_in) instead, takes a
/// [`checkpoint`](Self::checkpoint) between pushes and can
/// [`resume`](Self::resume) from it after a crash.
pub struct SegmentWriter {
    path: PathBuf,
    tmp: PathBuf,
    spool_path: PathBuf,
    /// Whether the temporary files are in a directory whose owner removes them.
    keep: bool,
    out: Sink,
    /// Holds the directories, then the size column, until they can be
    /// appended to `out`.
    spool: Sink,
    caps: u32,
    slice: Option<Slice>,
    files: u64,
    /// The unit count of a chunked segment.
    units: Option<u32>,
    /// The finished sections, by section id.
    spans: Vec<(usize, Span)>,
    kind: Kind,
    last_gram: Option<u32>,
    directory: Directory,
    encoded: Vec<u8>,
}

impl Drop for SegmentWriter {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.tmp);
            let _ = fs::remove_file(&self.spool_path);
        }
    }
}

impl SegmentWriter {
    /// Starts a segment for `file_count` files with the capabilities `caps`.
    /// With a `slice`, it is marked as holding only those partitions and
    /// accepts no gram outside them.
    pub fn create(path: &Path, caps: u32, slice: Option<Slice>, file_count: u32) -> Result<Self> {
        Self::start(path, caps, slice, file_count, [temp_path(path), temp_path(path)], false)
    }

    /// Like [`create`](Self::create), for a writer that can be resumed: its
    /// temporary files go into `dir` under fixed names and stay there if the
    /// writer is dropped or killed. `dir` must belong to this build alone and
    /// be on the filesystem of `path`; the caller removes it in the end.
    pub fn create_in(
        dir: &Path,
        path: &Path,
        caps: u32,
        slice: Option<Slice>,
        file_count: u32,
    ) -> Result<Self> {
        let parts = part_paths(dir);
        for part in &parts {
            match fs::remove_file(part) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => {} // left by a build that died before its first checkpoint
            }
        }
        Self::start(path, caps, slice, file_count, parts, true)
    }

    fn start(
        path: &Path,
        caps: u32,
        slice: Option<Slice>,
        file_count: u32,
        [tmp, spool_path]: [PathBuf; 2],
        keep: bool,
    ) -> Result<Self> {
        if caps & !CAP_ALL != 0 {
            return Err(Error::UnknownCapabilities(caps & !CAP_ALL));
        }
        if entry_exists(path)? {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        let spool = Sink::create(&spool_path)?;
        let out = Sink::create(&tmp).inspect_err(|_| drop(fs::remove_file(&spool_path)))?;
        let mut writer = Self {
            path: path.into(),
            tmp,
            spool_path,
            keep,
            out,
            spool,
            caps,
            slice,
            files: u64::from(file_count),
            units: None,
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
        // File ids, the size column, the slice, the units, and postings plus
        // directory per gram kind.
        1 + (self.caps & CAP_SIZE).count_ones() as usize
            + usize::from(self.slice.is_some())
            + usize::from(self.units.is_some())
            + 2 * (self.caps & CAP_ALL & !CAP_SIZE).count_ones() as usize
    }

    /// Makes this a chunked segment of `units` units: the g4 and w4 lists
    /// pushed then hold unit ids, and [`finish_chunked`](Self::finish_chunked) takes the
    /// files of each unit. Only before the first push.
    pub fn chunked(mut self, units: u32) -> Result<Self> {
        if self.units.is_some() || self.out.pos != header_len(self.section_count()) as u64 {
            return Err(Error::Invalid("a writer turns chunked once, before the first list"));
        }
        self.units = Some(units);
        // Room for one more section in the header.
        self.out.write(&[0; SECTION_ENTRY_LEN])?;
        self.out.end_section();
        Ok(self)
    }

    /// What the ids in the lists of `kind` are below.
    fn universe(&self, kind: Kind) -> u64 {
        self.units.filter(|_| kind.lists_units()).map_or(self.files, u64::from)
    }

    /// Adds the posting list of `gram`: non-empty, strictly ascending ids of
    /// files, or of units where a chunked segment lists those.
    pub fn push(&mut self, kind: Kind, gram: u32, ids: &[u32]) -> Result<()> {
        check_ids(ids, self.universe(kind))?;
        self.begin(kind, gram)?;
        self.directory.add(gram, self.out.offset(), &mut self.spool)?;
        self.encoded.clear();
        let universe = self.universe(kind);
        put_list(&mut self.encoded, ids, universe);
        self.out.write(&self.encoded)
    }

    /// Adds a partition's lists of grams of `kind`, after those pushed
    /// before. It must have been made for this writer's id count, and no
    /// list of the partition may be pushed by [`push`](Self::push).
    pub(crate) fn push_partition(&mut self, kind: Kind, partition: &mut Partition) -> Result<()> {
        if partition.is_empty() {
            return Ok(());
        }
        let (first, last) = (partition.first_gram, partition.last_gram);
        if partition.files != self.universe(kind) || kind.partition(first) != kind.partition(last) {
            return Err(Error::Invalid("partition of another segment"));
        }
        // Its blocks are whole only if nothing else of the partition came before.
        let same_kind = kind == self.kind;
        if same_kind && self.last_gram.is_some_and(|g| kind.partition(g) >= kind.partition(first)) {
            return Err(Error::Invalid("grams out of order"));
        }
        self.begin(kind, first)?;
        self.last_gram = Some(last);
        partition.end_block();
        let base = self.out.offset();
        let mut start = 0;
        for &(block, end) in &partition.ends {
            let encoded = &mut partition.blocks[start..end];
            let offset = u64::from_le_bytes(encoded[..8].try_into().unwrap()) + base;
            encoded[..8].copy_from_slice(&offset.to_le_bytes());
            self.directory.add_block(block, encoded, &mut self.spool)?;
            start = end;
        }
        if let Some((file, path)) = partition.spill.take() {
            let mut buf = vec![0u8; (partition.spilled as usize).min(1 << 20)];
            let mut at = 0;
            while at < partition.spilled {
                let chunk = ((partition.spilled - at) as usize).min(buf.len());
                file.read_exact_at(&mut buf[..chunk], at)?;
                self.out.write(&buf[..chunk])?;
                at += chunk as u64;
            }
            drop(file);
            fs::remove_file(path)?;
            partition.spilled = 0;
        }
        self.out.write(&partition.lists)
    }

    /// Checks that a list of `gram` may come next and makes way for it.
    fn begin(&mut self, kind: Kind, gram: u32) -> Result<()> {
        if self.caps & kind.cap() == 0 {
            return Err(Error::MissingCapability(kind.name()));
        }
        if kind < self.kind || (kind == self.kind && self.last_gram.is_some_and(|g| g >= gram)) {
            return Err(Error::Invalid("grams out of order"));
        }
        if u64::from(gram) >> kind.key_bits() != 0 {
            return Err(Error::Invalid("gram wider than its kind's keys"));
        }
        if self.slice.is_some_and(|slice| !slice.contains(kind, gram)) {
            return Err(Error::OutsideSlice);
        }
        while self.kind < kind {
            self.end_kind()?;
            self.kind = Kind::ALL[self.kind as usize + 1];
        }
        self.last_gram = Some(gram);
        if kind == Kind::W4 && gram == PACKED {
            self.caps |= CAP_PACKED;
        }
        Ok(())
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

    /// Bytes written so far, to the segment and to the spool.
    pub fn written(&self) -> u64 {
        self.out.pos + self.spool.pos
    }

    /// Makes everything pushed so far durable and returns the state that
    /// [`resume`](Self::resume) continues from. Only a writer made with
    /// [`create_in`](Self::create_in) keeps its files for that. The caller must store it
    /// durably too, and atomically: an older checkpoint stays usable until
    /// the first push after a newer one.
    pub fn checkpoint(&mut self) -> Result<Vec<u8>> {
        let mut words = Vec::new();
        words.extend(self.out.sync()?);
        words.extend(self.spool.sync()?);
        words.extend([u64::from(self.caps), self.files, self.kind as u64]);
        words.push(self.units.map_or(0, |units| u64::from(units) + 1));
        words.extend(self.slice.map_or([0; 3], |slice| slice.words().map(u64::from)));
        words.push(self.last_gram.map_or(0, |gram| u64::from(gram) + 1));
        words.push(self.spans.len() as u64);
        for (id, span) in &self.spans {
            words.extend([*id as u64, span.offset, span.len, u64::from(span.crc)]);
        }
        let directory = &self.directory;
        words.push(u64::from(directory.block));
        for node in [&directory.root, &directory.mid] {
            words.extend(node.bitmap);
            words.push(node.children.len() as u64);
            words.extend(&node.children);
        }
        words.push(directory.slots.len() as u64);
        words.extend(directory.slots.iter().map(|&slot| u64::from(slot)));
        words.push(directory.offsets.len() as u64);
        words.extend(&directory.offsets);
        let mut blob: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        blob.extend(u64::from(crc32c::crc32c(&blob)).to_le_bytes());
        Ok(blob)
    }

    /// Continues a writer made with [`create_in`](Self::create_in) from one
    /// of its [`checkpoint`](Self::checkpoint)s, dropping whatever was
    /// written after it.
    pub fn resume(dir: &Path, path: &Path, checkpoint: &[u8]) -> Result<Self> {
        // A CRC32C of the rest closes the checkpoint: the checks below
        // cannot tell a damaged directory offset from a real one.
        let Some((checkpoint, _)) = checkpoint
            .split_last_chunk::<8>()
            .filter(|(rest, crc)| u64::from(crc32c::crc32c(rest)) == u64::from_le_bytes(**crc))
        else {
            return Err(Error::Invalid("checkpoint is damaged"));
        };
        let mut words = Words(checkpoint.chunks_exact(8));
        let [tmp, spool_path] = part_paths(dir);
        let out = Sink::reopen(&tmp, words.take()?)?;
        let spool = Sink::reopen(&spool_path, words.take()?)?;
        let [caps, files, kind, units, start, end, step, last_gram] = words.take()?;
        let limit = u64::from(u32::MAX);
        if caps & !u64::from(CAP_ALL | CAP_PACKED) != 0 || files > limit || units > limit + 1 {
            return Err(Error::Invalid("checkpoint of another kind of segment"));
        }
        let slice = match end {
            0 => None,
            _ => Some(Slice::new(start as u16, end as u16, step as u16)?),
        };
        let mut spans = Vec::new();
        for _ in 0..words.next()? {
            let [id, offset, len, crc] = words.take()?;
            let sink = if id % 2 == 0 { &out } else { &spool };
            if offset.checked_add(len).is_none_or(|end| end > sink.start)
                || crc_file(sink.file.get_ref(), offset, len)? != crc as u32
            {
                let name = crate::SECTION_NAMES.get(id as usize);
                return Err(Error::Checksum(name.unwrap_or(&"unknown section")));
            }
            spans.push((id as usize, Span { offset, len, crc: crc as u32 }));
        }
        let block = words.next()? as u32;
        let mut node =
            || -> Result<Node> { Ok(Node { bitmap: words.take()?, children: words.list()? }) };
        let (root, mid) = (node()?, node()?);
        let slots = words.list()?.iter().map(|&slot| slot as u16).collect();
        let directory =
            Directory { root, mid, block, slots, offsets: words.list()?, encoded: Vec::new() };
        if directory.slots.len() != directory.offsets.len()
            || words.0.next().is_some()
            || !words.0.remainder().is_empty()
        {
            return Err(Error::Invalid("checkpoint has loose ends"));
        }
        Ok(Self {
            path: path.into(),
            tmp,
            spool_path,
            keep: true,
            out,
            spool,
            caps: caps as u32,
            slice,
            files,
            units: units.checked_sub(1).map(|units| units as u32),
            spans,
            kind: *Kind::ALL.get(kind as usize).ok_or(Error::Invalid("checkpoint kind"))?,
            last_gram: last_gram.checked_sub(1).map(|gram| gram as u32),
            directory,
            encoded: Vec::new(),
        })
    }

    /// Writes the file table and publishes the segment. `files` must yield
    /// exactly the `file_count` given to [`create`](Self::create), in file-id
    /// order.
    pub fn finish(self, files: impl IntoIterator<Item = FileEntry>) -> Result<()> {
        self.finish_with_units(files, 0, |_| Ok(()))
    }

    /// [`finish`](Self::finish) for a [`chunked`](Self::chunked) segment,
    /// with the files of each of its units.
    pub fn finish_chunked(
        self,
        files: impl IntoIterator<Item = FileEntry>,
        units: &UnitTable,
    ) -> Result<()> {
        if Some(units.unit_count()) != self.units || !units.files_below(self.files) {
            return Err(Error::Invalid("unit table differs from the unit and file counts"));
        }
        self.finish_with_units(files, CAP_UNITS, |out| units.write(out))
    }

    pub(crate) fn finish_with_units(
        mut self,
        files: impl IntoIterator<Item = FileEntry>,
        unit_caps: u32,
        write_units: impl FnOnce(&mut dyn FnMut(&[u8]) -> Result<()>) -> Result<()>,
    ) -> Result<()> {
        if (unit_caps & CAP_UNITS != 0) != self.units.is_some() {
            return Err(Error::Invalid("unit table differs from the unit and file counts"));
        }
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
        let spooled = self.spool.pos;
        self.spool.copy_into(0, &mut self.out)?;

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
            self.spool.copy_into(spooled, &mut self.out)?;
        }
        let mut caps = self.caps | unit_caps;
        if let Some(slice) = self.slice {
            caps |= CAP_SLICE;
            for word in slice.words() {
                self.out.write(&word.to_le_bytes())?;
            }
            self.spans.push((SECTION_SLICE, self.out.end_section()));
        }
        if self.units.is_some() {
            write_units(&mut |bytes| self.out.write(bytes))?;
            self.spans.push((SECTION_UNITS, self.out.end_section()));
        }
        self.out.file.write_all(&MAGIC)?;
        self.out.file.flush()?;
        let len = self.out.pos + MAGIC.len() as u64;

        self.spans.sort_by_key(|&(id, _)| id);
        let mut header = Vec::with_capacity(header_len(self.spans.len()));
        header.extend(MAGIC);
        header.extend(VERSION.to_le_bytes());
        header.extend((self.spans.len() as u16).to_le_bytes());
        header.extend(caps.to_le_bytes());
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
        assert_eq!(
            header.len(),
            header_len(self.section_count()),
            "header and the room left for it"
        );
        let file = self.out.file.get_mut();
        file.rewind()?;
        file.write_all(&header)?;
        file.sync_all()?;

        if self.keep {
            // Header, layout and section checksums are checked before publishing;
            // lists and directories were validated and encoded as they were written.
            crate::Segment::open(&self.tmp)?.verify_checksums()?;
        }
        fs::hard_link(&self.tmp, &self.path)?;
        // Until the link is durable, a resumable writer keeps its files.
        File::open(beside(&self.path))?.sync_all()?;
        self.keep = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_cannot_share_a_directory_block_with_a_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("segment");
        let mut writer = SegmentWriter::create(&path, CAP_ALL, None, 1).unwrap();
        writer.push(Kind::G4, 0, &[0]).unwrap();
        let mut partition = Partition::new(1);
        partition.push(1, &[0]).unwrap();
        assert!(writer.push_partition(Kind::G4, &mut partition).is_err());
    }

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
