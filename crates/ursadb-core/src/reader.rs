//! Memory-mapped segment reader.

use crate::codec::{bitmap_rank, put_list, read_low, select, set_bits, Ef, Postings};
use crate::grams::PACKED;
use crate::parallel::sync_dir;
use crate::units::{group_ends, UNITS_HEADER_LEN};
use crate::writer::{temp_path, Directory, Out};
use crate::{
    header_len, Chunking, Error, Kind, Result, Slice, BLOCK_BITS, BLOCK_GRAMS, BLOCK_HEADER_LEN,
    CAP_ALL, CAP_PACKED, CAP_REQUIRED_MASK, CAP_SIZE, CAP_SLICE, CAP_UNITS, CAP_UNIT_GROUPS,
    FILE_ID_LEN, MAGIC, NODE_BITMAP_LEN, SECTION_ENTRY_LEN, SECTION_FILE_IDS, SECTION_NAMES,
    SECTION_SIZES, SECTION_SLICE, SECTION_TABLE_AT, SECTION_UNITS, VERSION,
};
use memmap2::{Advice, Mmap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU8, Ordering};

/// How many fault-free queries in a row turn the cold read path off again.
#[cfg(target_os = "linux")]
const COLD_QUERIES: u8 = 8;

/// Queries left before this process stops treating segment reads as cold.
/// Kept per process, not per segment, so segments opened for each query
/// (ursadb with paths) still settle once the page cache is warm. A new process
/// starts cold.
#[cfg(target_os = "linux")]
static COLD_QUERIES_LEFT: AtomicU8 = AtomicU8::new(COLD_QUERIES);

#[cfg(target_os = "linux")]
fn major_faults() -> Option<libc::c_long> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage fills the structure on success.
    unsafe {
        (libc::getrusage(libc::RUSAGE_THREAD, usage.as_mut_ptr()) == 0)
            .then(|| usage.assume_init().ru_majflt)
    }
}

/// Whether a recent query in this process read segment pages from disk. A
/// scheduling hint for prefetch and overlap; it never changes results.
pub(crate) fn recent_disk_reads() -> bool {
    #[cfg(target_os = "linux")]
    return COLD_QUERIES_LEFT.load(Ordering::Relaxed) > 0;
    #[cfg(not(target_os = "linux"))]
    true
}

/// Runs `read` and reports whether the calling thread took a major fault.
pub(crate) fn observe_reads<T>(read: impl FnOnce() -> T) -> (T, bool) {
    #[cfg(target_os = "linux")]
    let before = major_faults();
    let result = read();
    #[cfg(target_os = "linux")]
    let faulted = matches!((before, major_faults()), (Some(b), Some(a)) if a > b);
    #[cfg(not(target_os = "linux"))]
    let faulted = false;
    (result, faulted)
}

/// Records one query: a major fault keeps the cold path on for the next
/// [`COLD_QUERIES`] queries, so a short cached lookup does not reset it.
pub(crate) fn note_query(faulted: bool) {
    #[cfg(target_os = "linux")]
    if faulted {
        COLD_QUERIES_LEFT.store(COLD_QUERIES, Ordering::Relaxed);
    } else {
        let _ = COLD_QUERIES_LEFT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = faulted;
}

fn page_size() -> usize {
    // SAFETY: _SC_PAGESIZE is a valid selector and takes no pointers.
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// A long sequential read releases its mapped pages each time it has got this far.
pub(crate) const RELEASE_BYTES: usize = 16 << 20;

/// Hands the whole pages within `bytes` back to the system and returns how
/// far from the start of `bytes` they reach.
///
/// # Safety
///
/// `bytes` must lie in the mapping of a segment. That is a shared read-only
/// mapping of a file that does not change, so a page given up comes back
/// from the file with the same contents when it is next read, and references
/// into it stay good. On any other memory this would destroy data.
unsafe fn release(bytes: &[u8]) -> usize {
    let page = page_size();
    let start = bytes.as_ptr() as usize;
    let (from, to) = (start.next_multiple_of(page), (start + bytes.len()) / page * page);
    if from >= to {
        return 0;
    }
    libc::madvise(from as *mut libc::c_void, to - from, libc::MADV_DONTNEED);
    to - start
}

/// How much one read-ahead request asks for. Linux cuts a longer request
/// down to the device's read-ahead or I/O size, and 128 KiB is the smallest
/// of those by default.
const AHEAD_BYTES: usize = 128 << 10;

/// Asks the system to start reading the pages of `bytes` from the file. A
/// segment is mapped for random access, where a page fault reads one page,
/// so whoever is about to read a long run of it says so first.
pub(crate) fn prefetch(bytes: &[u8]) {
    let page = page_size();
    for chunk in bytes.chunks(AHEAD_BYTES) {
        let start = chunk.as_ptr() as usize;
        let from = start / page * page;
        // SAFETY: MADV_WILLNEED is only a hint: it leaves the contents of
        // any memory alone.
        unsafe { libc::madvise(from as *mut _, start + chunk.len() - from, libc::MADV_WILLNEED) };
    }
}

/// [`prefetch`] for a reader that walks `bytes` in order and is now at
/// `pos`: keeps the reads one request ahead of it. `ahead` is how far they
/// have been asked for.
fn prefetch_ahead(bytes: &[u8], pos: usize, ahead: &mut usize) {
    // `pos` can come from a damaged directory, so it may be anywhere.
    if pos.saturating_add(AHEAD_BYTES) > *ahead {
        let from = pos.max(*ahead).min(bytes.len());
        *ahead = from + AHEAD_BYTES;
        prefetch(&bytes[from..bytes.len().min(*ahead)]);
    }
}

/// The pages of segment mappings a query has read. A page counts once
/// however often it is read, so the total is what the query reads from the
/// files with a cold page cache, before any read-ahead.
pub(crate) struct Touched {
    /// Zero when nobody counts.
    page: usize,
    /// Address ranges read, merged with the previous one when they continue it.
    ranges: Vec<(usize, usize)>,
}

impl Touched {
    pub(crate) fn new() -> Self {
        Self { page: page_size(), ranges: Vec::new() }
    }

    /// For a lookup nobody counts; allocates nothing.
    pub(crate) fn off() -> Self {
        Self { page: 0, ranges: Vec::new() }
    }

    pub(crate) fn add(&mut self, bytes: &[u8]) {
        if self.page == 0 || bytes.is_empty() {
            return;
        }
        let start = bytes.as_ptr() as usize;
        let end = start + bytes.len();
        // A walk in address order, like a scan of the sizes, grows one range.
        if let Some(last) = self.ranges.last_mut() {
            if (last.0..=last.1.next_multiple_of(self.page)).contains(&start) {
                last.1 = last.1.max(end);
                return;
            }
        }
        self.ranges.push((start, end));
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.ranges.extend(other.ranges);
    }

    /// The bytes of the distinct pages read.
    pub(crate) fn bytes(&self) -> u64 {
        let page = self.page.max(1);
        let mut pages: Vec<_> =
            self.ranges.iter().map(|&(start, end)| (start / page, end.div_ceil(page))).collect();
        pages.sort_unstable();
        let (mut total, mut seen) = (0, 0);
        for (from, to) in pages {
            total += to.saturating_sub(from.max(seen));
            seen = seen.max(to);
        }
        (total * page) as u64
    }
}

/// One section-table entry.
#[derive(Clone, Copy, Debug)]
pub struct Section {
    pub id: u32,
    pub offset: usize,
    pub len: usize,
    pub crc: u32,
}

/// What a chunked segment says about the units its g4 and w4 lists hold;
/// see [`crate::units`].
#[derive(Clone, Copy, Debug)]
pub struct Units {
    pub chunking: Chunking,
    /// Chunks and seams together.
    pub count: u32,
    /// Bytes of all the files, and of the distinct chunks in each build.
    pub input_bytes: u64,
    pub unique_bytes: u64,
    pub section: Section,
}

impl Units {
    fn parse(data: &[u8], section: Section, files: u32, grouped: bool) -> Option<(Self, usize)> {
        let bytes = data.first_chunk::<UNITS_HEADER_LEN>()?;
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let long = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        // The window is what queries rely on; only lengths a builder takes are accepted.
        let chunking = Chunking::new(word(4), word(8), word(12), word(0)).ok()?;
        let count = u32::try_from(long(16)).ok()?;
        let starts =
            UNITS_HEADER_LEN.checked_add(8usize.checked_mul((count as usize).checked_add(1)?)?)?;
        let memberships = usize::try_from(u64_at(data, starts - 8).ok()?).ok()?;
        let files_end = memberships.checked_mul(4)?.checked_add(starts)?;
        let groups = data.get(files_end..)?;
        if grouped == groups.is_empty() || !groups.len().is_multiple_of(8) {
            return None;
        }
        let (mut prev_file, mut prev_unit) = (0, 0);
        for (file, unit) in group_ends(groups) {
            if !(prev_file < file && file < files && prev_unit <= unit && unit <= count) {
                return None;
            }
            (prev_file, prev_unit) = (file, unit);
        }
        Some((
            Self { chunking, count, input_bytes: long(24), unique_bytes: long(32), section },
            files_end,
        ))
    }
}

/// An open segment. Lookups read the mapping directly and allocate nothing.
pub struct Segment {
    map: Mmap,
    /// The fast copy, if one was asked for and matches, and where each
    /// section it holds starts in it.
    fast: Option<(Mmap, [usize; SECTION_NAMES.len()])>,
    caps: u32,
    slice: Option<Slice>,
    units: Option<Units>,
    /// The end of the membership column, relative to the units section.
    unit_files_end: usize,
    files: u32,
    /// Every section in the table, including ones with ids this reader does not know.
    table: Vec<Section>,
    /// The known sections, by id.
    sections: [Option<Section>; 8],
}

/// Whether a fast copy holds the section with this id: every known section
/// but the posting lists.
fn fast_copied(id: u32) -> bool {
    let id = id as usize;
    id < SECTION_NAMES.len() && Kind::ALL.iter().all(|kind| kind.postings_section() != id)
}

/// Where the fast copy of the segment at `path` lives in `fast_dir`.
fn fast_copy_path(path: &Path, fast_dir: &Path) -> Result<PathBuf> {
    let name = path.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut name = name.to_os_string();
    name.push(".fast");
    Ok(fast_dir.join(name))
}

/// Maps the fast copy at `path` with where each section starts in it, if
/// it can be read and was made from the segment with this `header`.
fn open_fast_copy(
    path: &Path,
    header: &[u8],
    table: &[Section],
) -> Option<(Mmap, [usize; SECTION_NAMES.len()])> {
    // Whatever is wrong with the copy or its disk, the segment holds everything.
    let map = File::open(path).and_then(|file| unsafe { Mmap::map(&file) }).ok()?;
    let (mut at, mut end) = ([0; SECTION_NAMES.len()], header.len());
    for section in table.iter().filter(|section| fast_copied(section.id)) {
        at[section.id as usize] = end;
        end += section.len;
    }
    if map.len() != end || map[..header.len()] != *header {
        return None;
    }
    let _ = map.advise(Advice::Random);
    Some((map, at))
}

/// Checks that the bytes written to it are exactly `data`.
struct Expect<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Out for Expect<'_> {
    fn offset(&self) -> u64 {
        self.pos as u64
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        if self.data.get(self.pos..self.pos + bytes.len()) != Some(bytes) {
            return Err(Error::Corrupt("directory is not what a writer produces"));
        }
        self.pos += bytes.len();
        Ok(())
    }
}

fn slice(bytes: &[u8], offset: usize, len: usize) -> Result<&[u8]> {
    bytes
        .get(offset..)
        .and_then(|tail| tail.get(..len))
        .ok_or(Error::Corrupt("read outside section"))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(slice(bytes, offset, 8)?.try_into().unwrap()))
}

fn offset_at(bytes: &[u8], offset: usize) -> Result<usize> {
    usize::try_from(u64_at(bytes, offset)?).map_err(|_| Error::Corrupt("offset too large"))
}

/// The child in `slot` of the directory node at `node`, if any.
fn child(dir: &[u8], node: usize, slot: usize, touched: &mut Touched) -> Result<Option<usize>> {
    let bitmap = slice(dir, node, NODE_BITMAP_LEN)?;
    touched.add(bitmap);
    match bitmap_rank(bitmap, slot) {
        Some(rank) => {
            let at = node + NODE_BITMAP_LEN + 8 * rank;
            touched.add(slice(dir, at, 8)?);
            offset_at(dir, at).map(Some)
        }
        None => Ok(None),
    }
}

/// A parsed directory block.
struct Block<'a> {
    base: u64,
    count: usize,
    /// The grams' low 12 bits: a bitmap if `bitmap`, Elias-Fano otherwise.
    slots: &'a [u8],
    bitmap: bool,
    width: usize,
    offsets: &'a [u8],
    /// The bytes of the whole block.
    bytes: &'a [u8],
}

impl<'a> Block<'a> {
    fn parse(dir: &'a [u8], at: usize) -> Result<Self> {
        let header = slice(dir, at, BLOCK_HEADER_LEN)?;
        let base = u64::from_le_bytes(header[..8].try_into().unwrap());
        let count = u16::from_le_bytes(header[8..10].try_into().unwrap()) as usize;
        let (bitmap, width) = (header[10] != 0, header[11] as usize);
        let high_len = u16::from_le_bytes(header[12..14].try_into().unwrap()) as usize;
        if !(1..=BLOCK_GRAMS).contains(&count) || header[10] > 1 || width > 56 {
            return Err(Error::Corrupt("directory block shape"));
        }
        let slots_len =
            if bitmap { BLOCK_GRAMS / 8 } else { Ef::new(count, BLOCK_GRAMS as u64).byte_len() };
        let slots = slice(dir, at + BLOCK_HEADER_LEN, slots_len)?;
        let offsets_len = (count * width).div_ceil(8) + high_len;
        let offsets = slice(dir, at + BLOCK_HEADER_LEN + slots_len, offsets_len)?;
        let bytes = &dir[at..at + BLOCK_HEADER_LEN + slots_len + offsets_len];
        Ok(Self { base, count, slots, bitmap, width, offsets, bytes })
    }

    /// The index of `slot` among the block's grams, if it has that gram.
    fn rank(&self, slot: usize) -> Option<usize> {
        match self.bitmap {
            true => bitmap_rank(self.slots, slot).filter(|&rank| rank < self.count),
            false => Ef::new(self.count, BLOCK_GRAMS as u64).position(
                self.slots,
                self.count,
                slot as u64,
            ),
        }
    }

    fn slots(&self, out: &mut Vec<u16>) {
        match self.bitmap {
            true => out.extend(set_bits(self.slots).map(|slot| slot as u16)),
            false => out.extend(
                Ef::new(self.count, BLOCK_GRAMS as u64)
                    .values(self.slots, self.count)
                    .map(|slot| slot as u16),
            ),
        }
    }

    /// The posting offset of the block's `rank`-th gram.
    fn offset(&self, rank: usize) -> Result<u64> {
        let (low, high) = self.offsets.split_at((self.count * self.width).div_ceil(8));
        let bit = select(high, rank).ok_or(Error::Corrupt("directory block shape"))?;
        let offset = ((bit - rank) as u64) << self.width | read_low(low, rank, self.width);
        self.base.checked_add(offset).ok_or(Error::Corrupt("posting offset overflow"))
    }
}

impl Segment {
    /// Maps a segment and checks its header, section table and trailer.
    ///
    /// This is cheap and does not read the sections; [`verify`](Self::verify)
    /// does. The file must not change while it is open: published segments
    /// are immutable.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    /// Opens a segment and reads every section but the posting lists from
    /// its fast copy in `fast_dir`, written by [`Segment::write_fast_copy`].
    /// Those sections are what a lookup reads most often, so the copy can
    /// sit on a faster disk than the segment. A copy that is missing or
    /// cannot be read, or that was made from another segment, is ignored:
    /// the segment holds everything itself.
    pub fn open_with_fast_copy(path: &Path, fast_dir: &Path) -> Result<Self> {
        Self::open_with(path, Some(fast_dir))
    }

    fn open_with(path: &Path, fast_dir: Option<&Path>) -> Result<Self> {
        let file = File::open(path)?;
        let map = unsafe { Mmap::map(&file)? };
        if map.len() < MAGIC.len() {
            return Err(Error::Truncated);
        }
        if map[..8] != MAGIC {
            return Err(Error::BadMagic);
        }
        if map.len() < SECTION_TABLE_AT {
            return Err(Error::Truncated);
        }
        let version = u16::from_le_bytes(map[8..10].try_into().unwrap());
        if version != VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let count = u16::from_le_bytes(map[10..12].try_into().unwrap()) as usize;
        let header_len = header_len(count);
        if map.len() < header_len + MAGIC.len() {
            return Err(Error::Truncated);
        }
        let (header, crc) = map[..header_len].split_at(header_len - 4);
        if crc != crc32c::crc32c(header).to_le_bytes() {
            return Err(Error::Checksum("header"));
        }
        let caps = u32::from_le_bytes(map[12..16].try_into().unwrap());
        let known = CAP_ALL | CAP_SLICE | CAP_UNITS | CAP_UNIT_GROUPS | CAP_PACKED;
        let unknown = caps & CAP_REQUIRED_MASK & !known;
        if unknown != 0 {
            return Err(Error::UnknownCapabilities(unknown));
        }
        let body_end = map.len() - MAGIC.len();
        if u64_at(&map, 24)? != map.len() as u64 || map[body_end..] != MAGIC {
            return Err(Error::Truncated);
        }
        if header[header_len - 8..] != [0; 4] {
            return Err(Error::Corrupt("reserved header field is not zero"));
        }
        let files =
            u32::try_from(u64_at(&map, 16)?).map_err(|_| Error::Corrupt("file count too large"))?;

        let mut table = Vec::with_capacity(count);
        let mut sections = [None; 8];
        for entry in header[SECTION_TABLE_AT..header_len - 8].chunks(SECTION_ENTRY_LEN) {
            let section = Section {
                id: u32::from_le_bytes(entry[..4].try_into().unwrap()),
                crc: u32::from_le_bytes(entry[4..8].try_into().unwrap()),
                offset: offset_at(entry, 8)?,
                len: offset_at(entry, 16)?,
            };
            if table.last().is_some_and(|last: &Section| last.id >= section.id) {
                return Err(Error::Corrupt("section ids not ascending"));
            }
            if let Some(known) = sections.get_mut(section.id as usize) {
                *known = Some(section);
            }
            table.push(section);
        }
        // Sections tile the file between header and trailer: no gaps, no overlaps.
        let mut by_offset = table.clone();
        by_offset.sort_by_key(|section| (section.offset, section.len));
        let mut end = Some(header_len);
        for section in by_offset {
            end = end
                .filter(|&end| end == section.offset)
                .and(section.offset.checked_add(section.len));
        }
        if end != Some(body_end) {
            return Err(Error::Corrupt("sections do not tile the file"));
        }
        // A section exists exactly when its capability does, with the file table's lengths.
        let expected = |id: usize| match id {
            SECTION_SIZES => (caps & CAP_SIZE != 0).then_some(8 * files as usize),
            SECTION_FILE_IDS => Some(FILE_ID_LEN * files as usize),
            _ => (caps & Kind::ALL[id / 2].cap() != 0).then_some(0),
        };
        for (id, section) in sections.iter().enumerate() {
            let found = section.map(|section| if id < SECTION_SIZES { 0 } else { section.len });
            if found != expected(id) {
                return Err(Error::Corrupt("sections do not match the capabilities"));
            }
        }
        // A lookup reads a few pages scattered over the directories and the
        // lists. Reading ahead around each one would fill memory with pages
        // nobody asked for.
        for section in sections[..SECTION_SIZES].iter().flatten() {
            // Only a hint: a mapping that can't be split stays as it is.
            let _ = map.advise_range(Advice::Random, section.offset, section.len);
        }
        let fast = match fast_dir {
            Some(dir) => open_fast_copy(&fast_copy_path(path, dir)?, &map[..header_len], &table),
            None => None,
        };
        let mut segment = Self {
            map,
            fast,
            caps,
            slice: None,
            units: None,
            unit_files_end: 0,
            files,
            table,
            sections,
        };
        let stored = segment.table.iter().find(|section| section.id as usize == SECTION_SLICE);
        segment.slice = match (caps & CAP_SLICE != 0, stored) {
            (false, None) => None,
            (true, Some(section)) if section.len == 6 => {
                let bytes = segment.bytes(section);
                let word = |at: usize| u16::from_le_bytes([bytes[at], bytes[at + 1]]);
                let words = [word(0), word(2), word(4)];
                // Only the one spelling a writer produces is accepted.
                let slice = Slice::new(words[0], words[1], words[2]).ok();
                Some(slice.filter(|s| s.words() == words).ok_or(Error::Corrupt("slice bounds"))?)
            }
            _ => return Err(Error::Corrupt("sections do not match the capabilities")),
        };
        let stored = segment.table.iter().find(|section| section.id as usize == SECTION_UNITS);
        let grouped = caps & CAP_UNIT_GROUPS != 0;
        (segment.units, segment.unit_files_end) = match (caps & CAP_UNITS != 0, stored) {
            (false, None) if !grouped => (None, 0),
            (true, Some(section)) => {
                let (units, end) = Units::parse(segment.bytes(section), *section, files, grouped)
                    .ok_or(Error::Corrupt("units section header"))?;
                (Some(units), end)
            }
            _ => return Err(Error::Corrupt("sections do not match the capabilities")),
        };
        Ok(segment)
    }

    /// Writes the fast copy of the segment at `path` into `fast_dir`, for
    /// [`Segment::open_with_fast_copy`]: its header, then every section but
    /// the posting lists, in id order. The copy is checked against the
    /// section checksums and replaces any older one only once it is on disk.
    pub fn write_fast_copy(path: &Path, fast_dir: &Path) -> Result<PathBuf> {
        let segment = Self::open(path)?;
        let target = fast_copy_path(path, fast_dir)?;
        // Unique, so that copies made at the same time never share a file.
        let tmp = temp_path(&target);
        let written = (|| {
            let file = File::options().write(true).create_new(true).open(&tmp)?;
            let mut out = std::io::BufWriter::new(file);
            out.write_all(&segment.map[..header_len(segment.table.len())])?;
            for section in segment.table.iter().filter(|section| fast_copied(section.id)) {
                let bytes = segment.bytes(section);
                if crc32c::crc32c(bytes) != section.crc {
                    return Err(Error::Checksum(SECTION_NAMES[section.id as usize]));
                }
                out.write_all(bytes)?;
            }
            out.into_inner().map_err(|error| error.into_error())?.sync_all()?;
            Ok(std::fs::rename(&tmp, &target)?)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
        sync_dir(fast_dir)?;
        Ok(target)
    }

    /// Whether sections are read from a fast copy.
    pub fn has_fast_copy(&self) -> bool {
        self.fast.is_some()
    }

    /// The mapping that `section` is read from, and where it starts in it.
    fn place(&self, section: &Section) -> (&Mmap, usize) {
        match &self.fast {
            Some((fast, at)) if fast_copied(section.id) => (fast, at[section.id as usize]),
            _ => (&self.map, section.offset),
        }
    }

    fn bytes(&self, section: &Section) -> &[u8] {
        let (map, offset) = self.place(section);
        &map[offset..][..section.len]
    }

    /// Checks every section's CRC32C without decoding posting lists or directories.
    ///
    /// This is a media-integrity check (bit rot, truncation). It does not
    /// check posting-list encoding, ascending gram order or directory
    /// consistency, so it is no substitute for [`Segment::verify`].
    pub fn verify_checksums(&self) -> Result<()> {
        for section in &self.table {
            let main = &self.map[section.offset..][..section.len];
            let fast = self.fast.is_some() && fast_copied(section.id);
            for bytes in [Some(main), fast.then(|| self.bytes(section))].into_iter().flatten() {
                let mut crc = 0;
                for chunk in bytes.chunks(RELEASE_BYTES) {
                    prefetch(chunk);
                    crc = crc32c::crc32c_append(crc, chunk);
                    // SAFETY: a part of a mapping.
                    unsafe { release(chunk) };
                }
                if crc != section.crc {
                    let name = SECTION_NAMES.get(section.id as usize);
                    return Err(Error::Checksum(name.unwrap_or(&"unknown section")));
                }
            }
        }
        Ok(())
    }

    /// Reads the whole segment and accepts it only if it is, byte for byte,
    /// what a writer produces for its contents: every section checksum holds,
    /// every posting list is in its one valid encoding, and every directory
    /// is the one a writer builds for those lists. After this, lookups and
    /// [`cursor`](Self::cursor) cannot disagree. Run it before publishing
    /// a segment from an untrusted source.
    pub fn verify(&self) -> Result<()> {
        self.verify_checksums()?;
        let (mut ids, mut encoded) = (Vec::new(), Vec::new());
        for kind in Kind::ALL.into_iter().filter(|kind| self.caps & kind.cap() != 0) {
            let (dir, postings) = self.index(kind)?;
            let mut cursor = self.cursor(kind)?;
            let mut expect = Expect { data: dir, pos: 0 };
            let mut directory = Directory::new();
            let mut previous = None;
            let mut released = 0;
            loop {
                let pos = cursor.pos;
                if pos - released >= RELEASE_BYTES {
                    released = pos;
                    cursor.release();
                }
                let Some((gram, list)) = cursor.next()? else {
                    break;
                };
                if previous >= Some(gram) || u64::from(gram) >> kind.key_bits() != 0 {
                    return Err(Error::Corrupt("grams not ascending or out of range"));
                }
                if self.slice.is_some_and(|slice| !slice.contains(kind, gram)) {
                    return Err(Error::Corrupt("gram outside the slice"));
                }
                if (kind, gram) == (Kind::W4, PACKED) && self.caps & CAP_PACKED == 0 {
                    return Err(Error::Corrupt("packed files without their capability"));
                }
                previous = Some(gram);
                list.decode(&mut ids)?;
                encoded.clear();
                put_list(&mut encoded, &ids, self.universe(kind));
                if postings[pos..cursor.pos] != encoded {
                    return Err(Error::Corrupt("posting list is not what a writer produces"));
                }
                directory.add(gram, pos as u64, &mut expect)?;
            }
            directory.finish(&mut expect)?;
            if expect.pos != dir.len() {
                return Err(Error::Corrupt("directory is not what a writer produces"));
            }
        }
        let mut start = 0;
        let mut groups = group_ends(self.unit_group_bytes());
        let unit_count = self.units.map_or(0, |units| units.count);
        let (mut file_start, mut group) = (0, groups.next().unwrap_or((self.files, unit_count)));
        for unit in 0..unit_count {
            while unit == group.1 {
                file_start = group.0;
                group = groups.next().unwrap_or((self.files, unit_count));
            }
            let (files, end) = self.unit_files(unit, &mut Touched::off())?;
            let count = files.len();
            let ascending = files.clone().zip(files.clone().skip(1)).all(|(a, b)| a < b);
            if !ascending
                || files.clone().next().is_none_or(|id| id < file_start)
                || files.last().is_none_or(|id| id >= group.0)
            {
                return Err(Error::Corrupt("a unit's files empty, out of range or not ascending"));
            }
            if end - 4 * count != start {
                return Err(Error::Corrupt("units' files not back to back"));
            }
            start = end;
        }
        Ok(())
    }

    pub fn capabilities(&self) -> u32 {
        self.caps
    }

    /// The part of gram space this segment holds, if it is not all of it.
    pub fn slice(&self) -> Option<Slice> {
        self.slice
    }

    pub fn file_count(&self) -> u32 {
        self.files
    }

    /// The units the g4 and w4 lists hold, if the segment is chunked.
    pub fn units(&self) -> Option<Units> {
        self.units
    }

    pub(crate) fn unit_bytes(&self) -> Option<&[u8]> {
        self.units.map(|units| self.bytes(&units.section))
    }

    pub(crate) fn unit_group_bytes(&self) -> &[u8] {
        self.unit_bytes().map_or(&[], |bytes| &bytes[self.unit_files_end..])
    }

    /// The unit starts (including the last end) and their file memberships.
    pub(crate) fn unit_columns(&self) -> (&[u8], &[u8]) {
        let units = self.units.expect("chunked segment");
        let columns = &self.bytes(&units.section)[UNITS_HEADER_LEN..self.unit_files_end];
        columns.split_at(8 * (units.count as usize + 1))
    }

    /// What the ids in the posting lists of `kind` are below: the unit
    /// count where a chunked segment lists units, the file count otherwise.
    fn universe(&self, kind: Kind) -> u64 {
        let units = self.units.filter(|_| kind.lists_units());
        u64::from(units.map_or(self.files, |units| units.count))
    }

    /// The ids of the files that unit `unit` of a chunked segment is in,
    /// ascending, and where they end among all units' files.
    pub(crate) fn unit_files(
        &self,
        unit: u32,
        touched: &mut Touched,
    ) -> Result<(impl ExactSizeIterator<Item = u32> + Clone + '_, usize)> {
        let units = self.units.filter(|units| unit < units.count);
        let units = units.ok_or(Error::Invalid("unit id out of range"))?;
        let section = self.bytes(&units.section);
        let bounds = slice(section, UNITS_HEADER_LEN + 8 * unit as usize, 16)?;
        touched.add(bounds);
        let files =
            &section[UNITS_HEADER_LEN + 8 * (units.count as usize + 1)..self.unit_files_end];
        let (start, end) = (offset_at(bounds, 0)?, offset_at(bounds, 8)?);
        let list = start.checked_mul(4).zip(end.checked_mul(4));
        let list = list.and_then(|(start, end)| files.get(start..end));
        let list = list.ok_or(Error::Corrupt("unit files outside their section"))?;
        touched.add(list);
        let ids = list.chunks_exact(4).map(|id| u32::from_le_bytes(id.try_into().unwrap()));
        Ok((ids, end * 4))
    }

    /// The size of the segment file.
    pub fn byte_len(&self) -> usize {
        self.map.len()
    }

    /// The known sections, indexed like [`SECTION_NAMES`]; `None` if absent.
    pub fn sections(&self) -> &[Option<Section>; 8] {
        &self.sections
    }

    /// Every section in the file, in id order, including ones this reader
    /// does not know.
    pub fn section_table(&self) -> &[Section] {
        &self.table
    }

    fn section(&self, index: usize) -> &[u8] {
        self.sections[index].as_ref().map_or(&[], |section| self.bytes(section))
    }

    /// The size in bytes of file `id`.
    pub fn size(&self, id: u32) -> Result<u64> {
        self.size_counted(id, &mut Touched::off())
    }

    pub(crate) fn size_counted(&self, id: u32, touched: &mut Touched) -> Result<u64> {
        if self.caps & CAP_SIZE == 0 {
            return Err(Error::MissingCapability("size"));
        }
        self.check_id(id)?;
        let entry = slice(self.section(SECTION_SIZES), 8 * id as usize, 8)?;
        touched.add(entry);
        Ok(u64::from_le_bytes(entry.try_into().unwrap()))
    }

    /// The catalog id and sha256 of file `id`.
    pub fn file_id(&self, id: u32) -> Result<(u64, [u8; 32])> {
        self.file_id_counted(id, &mut Touched::off())
    }

    pub(crate) fn file_id_counted(
        &self,
        id: u32,
        touched: &mut Touched,
    ) -> Result<(u64, [u8; 32])> {
        self.check_id(id)?;
        let entry = slice(self.section(SECTION_FILE_IDS), FILE_ID_LEN * id as usize, FILE_ID_LEN)?;
        touched.add(entry);
        let catalog_id = u64::from_le_bytes(entry[..8].try_into().unwrap());
        Ok((catalog_id, entry[8..].try_into().unwrap()))
    }

    /// Queues reads of the mapped ranges before touching the catalog ids.
    /// The query evaluator's ids are sorted; any that are not only start a
    /// new range.
    pub(crate) fn prefetch_file_ids(&self, ids: &[u32]) {
        if ids.len() < 32 {
            return;
        }
        let page = page_size();
        let (map, start) = self.place(self.sections[SECTION_FILE_IDS].as_ref().unwrap());
        let offset = |id| start + FILE_ID_LEN * id as usize;
        for range in ids.chunk_by(|&a, &b| b >= a && (b - a) as usize <= page / FILE_ID_LEN) {
            let start = offset(range[0]);
            let end = offset(*range.last().unwrap()) + size_of::<u64>();
            let _ = map.advise_range(Advice::WillNeed, start, end - start);
        }
    }

    fn check_id(&self, id: u32) -> Result<()> {
        if id >= self.files {
            return Err(Error::Invalid("file id out of range"));
        }
        Ok(())
    }

    fn index(&self, kind: Kind) -> Result<(&[u8], &[u8])> {
        if self.caps & kind.cap() == 0 {
            return Err(Error::MissingCapability(kind.name()));
        }
        Ok((self.section(kind.directory_section()), self.section(kind.postings_section())))
    }

    /// The posting list of `gram`, or `None` if it has none. Most g4 lists
    /// leave out the packed files (see [`crate::grams`]). A gram outside the
    /// segment's slice is an error: its files are not known.
    pub fn postings(&self, kind: Kind, gram: u32) -> Result<Option<Postings<'_>>> {
        let mut touched = Touched::off();
        self.posting_bytes(kind, gram, &mut touched)?
            .map(|bytes| self.parse_list(kind, bytes, &mut touched))
            .transpose()
    }

    pub(crate) fn posting_bytes(
        &self,
        kind: Kind,
        gram: u32,
        touched: &mut Touched,
    ) -> Result<Option<&[u8]>> {
        let (dir, postings) = self.index(kind)?;
        if self.slice.is_some_and(|slice| !slice.contains(kind, gram)) {
            return Err(Error::OutsideSlice);
        }
        let root_at = dir.len().wrapping_sub(8);
        let root = offset_at(dir, root_at)?;
        touched.add(&dir[root_at..]);
        let Some(mid) = child(dir, root, (gram >> 22) as usize, touched)? else {
            return Ok(None);
        };
        let Some(block) = child(dir, mid, (gram >> BLOCK_BITS) as usize & 1023, touched)? else {
            return Ok(None);
        };
        let block = Block::parse(dir, block)?;
        touched.add(block.bytes);
        let Some(rank) = block.rank(gram as usize % BLOCK_GRAMS) else {
            return Ok(None);
        };
        let offset = block.offset(rank)?;
        let list = usize::try_from(offset).ok().and_then(|offset| postings.get(offset..));
        list.map(Some).ok_or(Error::Corrupt("posting offset outside section"))
    }

    pub(crate) fn parse_list<'a>(
        &self,
        kind: Kind,
        list: &'a [u8],
        touched: &mut Touched,
    ) -> Result<Postings<'a>> {
        let (parsed, tag_len) = Postings::parse(list, self.universe(kind))?;
        touched.add(&list[..tag_len]);
        Ok(parsed)
    }

    /// Walks every gram of `kind` with its posting list, in ascending gram order.
    pub fn cursor(&self, kind: Kind) -> Result<Cursor<'_>> {
        let (dir, postings) = self.index(kind)?;
        Ok(Cursor {
            dir,
            postings,
            universe: self.universe(kind),
            root: offset_at(dir, dir.len().wrapping_sub(8))?,
            mid: 0,
            next_block: 0,
            end_block: 1024 * 1024,
            base: 0,
            slots: Vec::new(),
            next_slot: 0,
            pos: 0,
            block_at: 0,
            released: [0; 2],
            ahead: [0; 2],
        })
    }

    /// The first directory block and posting offset of each nonempty partition.
    pub(crate) fn partition_starts(&self, kind: Kind) -> Result<Vec<Option<PartitionStart>>> {
        let cursor = self.cursor(kind)?;
        let (dir, root) = (cursor.dir, cursor.root);
        let mut starts = vec![None; crate::PARTITIONS];
        let mut offsets = Vec::new();
        for top in set_bits(slice(dir, root, NODE_BITMAP_LEN)?) {
            let mid = child(dir, root, top, &mut Touched::off())?.expect("set bit");
            for slot in set_bits(slice(dir, mid, NODE_BITMAP_LEN)?) {
                let block = top * 1024 + slot;
                let part = kind.partition((block as u32) << BLOCK_BITS) as usize;
                let start = starts.get_mut(part).ok_or(Error::Corrupt("gram outside kind"))?;
                if start.is_none() {
                    let at = child(dir, mid, slot, &mut Touched::off())?.expect("set bit");
                    let pos = offset_at(dir, at)?;
                    offsets.push(pos);
                    *start = Some(PartitionStart { block, mid, at, pos, end: 0 });
                }
            }
        }
        if offsets.first().copied().unwrap_or(cursor.postings.len()) != 0 {
            return Err(Error::Corrupt("postings without directory entries"));
        }
        let ends = offsets.into_iter().skip(1).chain([cursor.postings.len()]);
        for (start, end) in starts.iter_mut().flatten().zip(ends) {
            if end <= start.pos || end > cursor.postings.len() {
                return Err(Error::Corrupt("posting offset outside section"));
            }
            start.end = end;
        }
        Ok(starts)
    }

    pub(crate) fn partition_cursor(
        &self,
        kind: Kind,
        partition: usize,
        start: PartitionStart,
    ) -> Result<Cursor<'_>> {
        let mut cursor = self.cursor(kind)?;
        cursor.next_block = start.block;
        cursor.end_block =
            (partition + 1) << (kind.key_bits() - crate::PARTITION_BITS - BLOCK_BITS);
        cursor.mid = start.mid;
        cursor.postings = &cursor.postings[..start.end];
        cursor.pos = start.pos;
        cursor.released = [start.pos, start.at];
        cursor.ahead = [start.pos, start.at];
        Ok(cursor)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct PartitionStart {
    block: usize,
    mid: usize,
    at: usize,
    pos: usize,
    end: usize,
}

/// Sequential reader over one gram kind; see [`Segment::cursor`].
pub struct Cursor<'a> {
    dir: &'a [u8],
    postings: &'a [u8],
    universe: u64,
    root: usize,
    /// Offset of the mid node that covers `next_block`.
    mid: usize,
    /// The next block to look at, as the gram's top 20 bits.
    next_block: usize,
    end_block: usize,
    /// First gram of the loaded block, and the slots it has grams in.
    base: u32,
    slots: Vec<u16>,
    next_slot: usize,
    /// Offset of the next list in the postings section.
    pos: usize,
    /// Offset of the loaded block in the directory.
    block_at: usize,
    /// How much of the postings and of the directory `release` has dealt with.
    released: [usize; 2],
    /// How far into the postings and the directory reads have been asked for.
    ahead: [usize; 2],
}

impl<'a> Cursor<'a> {
    /// Loads the next non-empty block; false when the directory is exhausted.
    fn load_block(&mut self) -> Result<bool> {
        while self.next_block < self.end_block {
            if self.next_block & 1023 == 0 {
                // At a mid node boundary: find the next mid node that exists.
                let mut found = false;
                for top in self.next_block >> 10..self.end_block.div_ceil(1024) {
                    if let Some(mid) = child(self.dir, self.root, top, &mut Touched::off())? {
                        (self.mid, self.next_block, found) = (mid, top << 10, true);
                        break;
                    }
                }
                if !found || self.next_block >= self.end_block {
                    return Ok(false);
                }
            }
            let block = self.next_block;
            self.next_block += 1;
            if let Some(at) = child(self.dir, self.mid, block % 1024, &mut Touched::off())? {
                prefetch_ahead(self.dir, at, &mut self.ahead[1]);
                self.base = (block as u32) << BLOCK_BITS;
                self.slots.clear();
                Block::parse(self.dir, at)?.slots(&mut self.slots);
                self.block_at = at;
                self.next_slot = 0;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Hands the pages the cursor has passed since the last call back to
    /// the system: the lists before the next one and the directory before
    /// the loaded block. A long walk calls this now and then so that it does
    /// not keep the whole segment in memory.
    pub(crate) fn release(&mut self) {
        let [postings, dir] = &mut self.released;
        // SAFETY: both are parts of the segment's mapping.
        unsafe {
            *postings += release(&self.postings[*postings..self.pos]);
            *dir += release(&self.dir[*dir..self.block_at.max(*dir)]);
        }
    }

    #[allow(clippy::should_implement_trait)] // fallible, so not an Iterator
    pub fn next(&mut self) -> Result<Option<(u32, Postings<'a>)>> {
        while self.next_slot == self.slots.len() {
            if !self.load_block()? {
                return match self.pos == self.postings.len() {
                    true => Ok(None),
                    false => Err(Error::Corrupt("postings without directory entries")),
                };
            }
        }
        let gram = self.base | u32::from(self.slots[self.next_slot]);
        self.next_slot += 1;
        prefetch_ahead(self.postings, self.pos, &mut self.ahead[0]);
        let (list, tag_len) = Postings::parse(&self.postings[self.pos..], self.universe)?;
        self.pos += tag_len + list.byte_len()?;
        // A list longer than one request is asked for whole.
        if self.pos > self.ahead[0] {
            prefetch(&self.postings[self.ahead[0]..self.pos]);
            self.ahead[0] = self.pos;
        }
        Ok(Some((gram, list)))
    }
}
