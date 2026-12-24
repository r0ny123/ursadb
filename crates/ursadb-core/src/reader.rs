//! Reads a segment from its mapping, checking each page when it is first used.

use crate::layout::*;
use crate::output::{entry_len, for_entry_len, read_entry, Buffer};
use crate::set::Set;
use crate::units::{Chunking, UNITS_HEADER_LEN};
use crate::workdir::beside;
use crate::{Error, FileEntry, Result};
use memmap2::{Advice, Mmap, UncheckedAdvice};
use std::ffi::OsString;
use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// What a chunked segment says about its units; see [`crate::units`].
#[derive(Clone, Copy, Debug)]
pub struct Units {
    pub chunking: Chunking,
    /// Chunks and seams together.
    pub count: u32,
    /// Bytes of all the files, and of the distinct chunks in each build.
    pub input_bytes: u64,
    pub unique_bytes: u64,
}

/// An open segment.
pub struct Segment {
    path: PathBuf,
    map: Mmap,
    /// The fast copy, if one was asked for and matches.
    fast: Option<Mmap>,
    pub(crate) header: Header,
    units: Option<Units>,
    /// A bit for every page that was found intact.
    intact: Vec<AtomicU64>,
}

/// The pages of a segment that a query has read. A page counts once however
/// often it is read, so the total is what the query reads from the file
/// with a cold page cache, before any read-ahead.
#[derive(Default)]
pub(crate) struct Touched {
    /// A bit per page; empty if nobody wants to know.
    seen: Vec<u64>,
    pub pages: u64,
}

impl Touched {
    fn add(&mut self, page: u64) {
        if let Some(seen) = self.seen.get_mut(page as usize / 64) {
            self.pages += !*seen >> (page % 64) & 1;
            *seen |= 1 << (page % 64);
        }
    }
}

/// Where a row is.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Row {
    pub offset: u64,
    pub len: u64,
    pub count: u32,
    pub by_suffix: bool,
}

/// Some rows that follow each other, from the start of a group.
pub(crate) struct Group<'a> {
    offset: u64,
    pub counts: &'a [u8],
    /// Of those that are long.
    pub records: &'a [[u8; LONG_LEN]],
    entry_len: u64,
}

impl Group<'_> {
    fn extent(&self) -> Result<Extent> {
        let short = self.counts.iter().map(|&n| if is_long(n) { 0 } else { u32::from(n) });
        let long = self.records.iter().map(|record| u64::from(le32(&record[4..]) & !BY_SUFFIX));
        let len = u64::from(short.sum::<u32>()) * self.entry_len + long.sum::<u64>();
        match self.offset.checked_add(len) {
            Some(_) => Ok(Extent { offset: self.offset, len }),
            None => Err(Error::Corrupt("row offset")),
        }
    }

    /// The row at this offset with this many entries, or the long one that
    /// the record tells of.
    fn row(&self, offset: u64, count: u8, record: Option<&[u8; LONG_LEN]>) -> Result<Row> {
        let Some(record) = record else {
            let (count, len) = (u32::from(count), u64::from(count) * self.entry_len);
            return Ok(Row { offset, len, count, by_suffix: false });
        };
        let (count, bytes) = (le32(record), le32(&record[4..]));
        let (len, by_suffix) = (u64::from(bytes & !BY_SUFFIX), bytes & BY_SUFFIX != 0);
        if !by_suffix && len != u64::from(count) * self.entry_len {
            return Err(Error::Corrupt("length of a row"));
        }
        Ok(Row { offset, len, count, by_suffix })
    }

    fn last(&self) -> Result<Row> {
        let (&count, counts) = self.counts.split_last().expect("a group has rows");
        let (last, records) = match self.records.split_last() {
            Some((last, records)) if is_long(count) => (Some(last), records),
            _ => (None, self.records),
        };
        let before = Group { counts, records, ..*self }.extent()?;
        self.row(before.offset + before.len, count, last)
    }

    /// Calls `each` for the rows, numbered from 0.
    pub fn each(&self, mut each: impl FnMut(usize, Row) -> Result<()>) -> Result<()> {
        // Which also says that no offset overflows.
        let mut offset = self.extent()?.offset;
        let mut records = self.records.iter();
        for (nth, &count) in self.counts.iter().enumerate() {
            let record = if is_long(count) { records.next() } else { None };
            let row = self.row(offset, count, record)?;
            offset += row.len;
            each(nth, row)?;
        }
        Ok(())
    }
}

/// Which entries of a row to take.
#[derive(Clone, Copy)]
pub(crate) struct Wanted {
    /// The low bits of the row's number, which tell the rows apart that
    /// one of a small segment stands for. None for all, and so is this:
    pub row_low: Option<u8>,
    pub suffix: Option<u8>,
}

/// Where the fast copy of the segment at `path` lives in `fast_dir`.
fn fast_copy_path(path: &Path, fast_dir: &Path) -> Result<PathBuf> {
    let name = path.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut name = OsString::from(name);
    name.push(".fast");
    Ok(fast_dir.join(name))
}

fn map(path: &Path) -> Result<Mmap> {
    // SAFETY: segments are never written to once they are in place.
    let map = unsafe { Mmap::map(&File::open(path)?)? };
    // A lookup reads a few pages scattered over the file. Reading ahead
    // around each would fill memory with pages nobody asked for.
    let _ = map.advise(Advice::Random);
    Ok(map)
}

impl Segment {
    /// Maps a segment and checks its header. Pages are checked when they are
    /// first read. The file must not change while it is open: segments that
    /// are in place are never written to.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, None)
    }

    /// Opens a segment and reads all but its rows and tiles from its fast copy
    /// in `fast_dir`, written by [`Segment::write_fast_copy`]. Every lookup
    /// reads some of that, so the copy can sit on a faster disk. A copy that
    /// is missing or was made from another segment is ignored.
    pub fn open_with_fast_copy(path: &Path, fast_dir: &Path) -> Result<Self> {
        Self::open_with(path, Some(fast_dir))
    }

    fn open_with(path: &Path, fast_dir: Option<&Path>) -> Result<Self> {
        let map_len = |map: &Mmap| map.len() as u64;
        let map = map(path)?;
        let page = &map[..map.len().min(PAGE)];
        let header = Header::decode(page, map_len(&map))?;
        let sum_sums = header.section(Section::SumSums).offset as usize;
        header.check(page, &map[sum_sums..])?;
        let fast = match fast_dir {
            Some(dir) => self::map(&fast_copy_path(path, dir)?).ok().filter(|fast| {
                let left_out = header.tables_start() - PAGE_U64;
                map_len(fast) == map_len(&map) - left_out
                    && header.check(&fast[..PAGE], &fast[sum_sums - left_out as usize..]).is_ok()
            }),
            None => None,
        };
        let pages = map.len().div_ceil(PAGE);
        let intact = (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
        let path = path.to_owned();
        let mut segment = Self { path, map, fast, header, units: None, intact };
        if segment.header.chunked {
            segment.units = Some(segment.read_units()?);
        }
        Ok(segment)
    }

    fn read_units(&self) -> Result<Units> {
        let section = self.header.section(Section::Units);
        let bytes = self.read(section.offset, UNITS_HEADER_LEN as u64, &mut Touched::default())?;
        let word = |nth: usize| le32(&bytes[4 * nth..]);
        let chunking = Chunking::new(word(1), word(2), word(3), word(0))?;
        let columns = u64::from(self.header.columns);
        let starts_end = UNITS_HEADER_LEN as u64 + 8 * (columns + 1);
        if le64(&bytes[16..]) != columns || section.len < starts_end {
            return Err(Error::Corrupt("units section"));
        }
        Ok(Units {
            chunking,
            count: self.header.columns,
            input_bytes: le64(&bytes[24..]),
            unique_bytes: le64(&bytes[32..]),
        })
    }

    /// Counts the pages that are read from now on.
    pub(crate) fn touched(&self) -> Touched {
        Touched { seen: vec![0; self.intact.len()], pages: 0 }
    }

    /// The bytes at an offset of the file, wherever they are kept.
    fn at(&self, offset: u64, len: u64) -> Result<&[u8]> {
        let tables = self.header.tables_start();
        let (map, from) = match &self.fast {
            Some(fast) if offset >= tables => (fast, offset - tables + PAGE_U64),
            _ => (&self.map, offset),
        };
        let end = from.checked_add(len).filter(|&end| end <= map.len() as u64);
        match end {
            Some(end) => Ok(&map[from as usize..end as usize]),
            None => Err(Error::Corrupt("offset outside the file")),
        }
    }

    /// Reads `len` bytes at `offset` of the file from intact pages.
    #[inline]
    pub(crate) fn read(&self, offset: u64, len: u64, touched: &mut Touched) -> Result<&[u8]> {
        let bytes = self.at(offset, len)?;
        if len > 0 {
            let pages = offset / PAGE_U64..(offset + len).div_ceil(PAGE_U64);
            for page in pages.clone() {
                let seen = self.intact[page as usize / 64].load(Ordering::Relaxed);
                if seen >> (page % 64) & 1 == 0 {
                    if page + 1 < pages.end {
                        self.prefetch(page * PAGE_U64, (pages.end - page) * PAGE_U64);
                    }
                    self.check_page(page)?;
                }
                touched.add(page);
            }
        }
        Ok(bytes)
    }

    #[cold]
    fn check_page(&self, page: u64) -> Result<()> {
        self.check_sum(page, self.at(page * PAGE_U64, PAGE_U64)?)?;
        self.intact[page as usize / 64].fetch_or(1 << (page % 64), Ordering::Relaxed);
        Ok(())
    }

    fn check_sum(&self, page: u64, bytes: &[u8]) -> Result<()> {
        let sums = self.header.section(Section::PageSums);
        let first_sums = sums.offset / PAGE_U64;
        let expected = if page < first_sums {
            self.read(sums.offset + 4 * page, 4, &mut Touched::default())?
        } else {
            // The digest in the header covers these.
            self.at(self.header.section(Section::SumSums).offset + 4 * (page - first_sums), 4)?
        };
        match crc32c::crc32c(bytes) == le32(expected) {
            true => Ok(()),
            false => Err(Error::Checksum(format!("page {page}"))),
        }
    }

    /// Reads `len` bytes at `at` of a section.
    pub(crate) fn section(
        &self,
        section: Section,
        at: u64,
        len: u64,
        touched: &mut Touched,
    ) -> Result<&[u8]> {
        let extent = self.header.section(section);
        if at.checked_add(len).is_none_or(|end| end > extent.len) {
            return Err(Error::Corrupt("offset outside its section"));
        }
        self.read(extent.offset + at, len, touched)
    }

    /// Asks for these bytes ahead of reading them. A segment is mapped for
    /// random access, where a page fault reads one page.
    pub(crate) fn prefetch(&self, offset: u64, len: u64) {
        // Linux cuts longer requests down to the disk's read-ahead.
        const AHEAD: usize = 128 << 10;
        #[cfg(target_os = "linux")]
        for bytes in self.at(offset, len).unwrap_or_default().chunks(AHEAD) {
            let from = bytes.as_ptr() as usize / PAGE * PAGE;
            let len = bytes.as_ptr() as usize + bytes.len() - from;
            // SAFETY: a hint, which leaves the contents of any memory alone.
            unsafe { libc::madvise(from as *mut _, len, libc::MADV_WILLNEED) };
        }
    }

    /// Asks for what every lookup reads some of.
    pub(crate) fn prefetch_directory(&self) {
        let long = self.header.section(Section::Long);
        let start = self.header.tables_start();
        self.prefetch(start, long.offset + long.len - start);
    }

    /// Gives back the memory of the pages in this range. If they are read
    /// again, they come from the file and are checked again.
    pub(crate) fn release(&self, offset: u64, len: u64) {
        // Linux maps pages around the one that is read if it has them.
        const AROUND: u64 = 64 << 10;
        let from = (offset.saturating_sub(AROUND) / PAGE_U64 * PAGE_U64) as usize;
        let to = (offset + len + AROUND).next_multiple_of(PAGE_U64) as usize;
        let to = self.map.len().min(to);
        if from < to {
            for page in from / PAGE..to.div_ceil(PAGE) {
                self.intact[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
            }
            // SAFETY: a shared mapping of a file that does not change: the
            // same bytes are read again if anyone asks.
            let _ = unsafe {
                self.map.unchecked_advise_range(UncheckedAdvice::DontNeed, from, to - from)
            };
        }
    }

    /// Gives back the memory of the directory for these numbers, whole
    /// partitions. That of a small segment is not worth the time.
    pub(crate) fn release_directory(&self, numbers: &Range<usize>) -> Result<()> {
        if self.header.row_bits == LARGE_ROW_BITS {
            let groups = numbers.start / GROUP_ROWS..numbers.end / GROUP_ROWS;
            // How many long rows are before a group.
            let long = |group: usize| -> Result<usize> {
                let at = (group * GROUP_LEN + 8) as u64;
                let count = self.section(Section::Groups, at, 4, &mut Touched::default())?;
                Ok(le32(count) as usize)
            };
            let long = long(groups.start)?..long(groups.end - 1)?;
            let release = |section, len, range: Range<usize>| {
                let offset = self.header.section(section).offset + (range.start * len) as u64;
                self.release(offset, (range.len() * len) as u64);
            };
            release(Section::Long, LONG_LEN, long);
            release(Section::Counts, 1, numbers.clone());
            release(Section::Groups, GROUP_LEN, groups);
        }
        Ok(())
    }

    /// The number of entries in the row of a place, which is all it takes to
    /// tell a rare value.
    pub(crate) fn count_byte(&self, place: u32, touched: &mut Touched) -> Result<u8> {
        let row = row_of(place) >> (LARGE_ROW_BITS - self.header.row_bits);
        Ok(self.section(Section::Counts, u64::from(row), 1, touched)?[0])
    }

    /// Finds the row of a place.
    pub(crate) fn row(&self, place: u32, touched: &mut Touched) -> Result<Row> {
        let row = (row_of(place) >> (LARGE_ROW_BITS - self.header.row_bits)) as usize;
        let group = self.group(row / GROUP_ROWS, row % GROUP_ROWS + 1, touched)?;
        group.last()
    }

    /// The first `rows` rows of a group.
    fn group(&self, group: usize, rows: usize, touched: &mut Touched) -> Result<Group<'_>> {
        let at = (group * GROUP_ROWS) as u64;
        let counts = self.section(Section::Counts, at, rows as u64, touched)?;
        let at = (group * GROUP_LEN) as u64;
        let entry = self.section(Section::Groups, at, GROUP_LEN as u64, touched)?;
        let long: usize = counts.iter().map(|&count| usize::from(is_long(count))).sum();
        let (at, len) = (u64::from(le32(&entry[8..])), LONG_LEN as u64);
        let records = self.section(Section::Long, at * len, long as u64 * len, touched)?;
        let entry_len = entry_len(self.header.row_bits, self.header.columns) as u64;
        Ok(Group { offset: le64(entry), counts, records: records.as_chunks().0, entry_len })
    }

    /// The groups of the rows that stand for these numbers, each with the
    /// first number it stands for.
    pub(crate) fn groups(
        &self,
        numbers: Range<usize>,
    ) -> impl Iterator<Item = Result<(usize, Group<'_>)>> {
        let shift = LARGE_ROW_BITS - self.header.row_bits;
        let groups =
            (numbers.start >> shift) / GROUP_ROWS..(numbers.end >> shift).div_ceil(GROUP_ROWS);
        groups.map(move |nth| {
            let group = self.group(nth, GROUP_ROWS, &mut Touched::default())?;
            Ok(((nth * GROUP_ROWS) << shift, group))
        })
    }

    /// Where the rows that stand for these numbers lie, whole groups: a few
    /// stretches, as a builder writes them.
    pub(crate) fn runs(&self, numbers: Range<usize>) -> Result<Vec<Extent>> {
        let mut runs: Vec<Extent> = Vec::new();
        for group in self.groups(numbers) {
            let Extent { offset, len } = group?.1.extent()?;
            match runs.last_mut() {
                Some(run) if run.offset + run.len == offset => run.len += len,
                _ => runs.push(Extent { offset, len }),
            }
        }
        Ok(runs)
    }

    /// Appends these stretches to `out`, but does not read them by way of the
    /// mapping: taking back its memory costs all threads time.
    /// `file` is the segment's. All pages are checked.
    pub(crate) fn load(&self, file: &File, runs: &[Extent], out: &mut Buffer) -> Result<()> {
        for run in runs {
            let start = out.len();
            let first = run.offset / PAGE_U64;
            let end = (run.offset + run.len).next_multiple_of(PAGE_U64);
            // Rows are never the end of the file, so this is also in memory.
            self.at(run.offset, run.len)?;
            out.resize(start + (end - first * PAGE_U64) as usize);
            let bytes = &mut out.bytes()[start..];
            file.read_exact_at(bytes, first * PAGE_U64)?;
            for (page, bytes) in (first..).zip(bytes.chunks_exact(PAGE)) {
                self.check_sum(page, bytes)?;
            }
            let skip = (run.offset % PAGE_U64) as usize;
            bytes.copy_within(skip..skip + run.len as usize, 0);
            out.resize(start + run.len as usize);
        }
        Ok(())
    }

    /// Opens the segment's file once more, to read it with [`Segment::load`].
    pub(crate) fn file_to_load(&self) -> Result<File> {
        Ok(File::open(&self.path)?)
    }

    /// Adds the columns in a row's wanted entries to `found`.
    pub(crate) fn columns(
        &self,
        row: Row,
        wanted: Wanted,
        touched: &mut Touched,
        found: &mut Set,
    ) -> Result<()> {
        let columns = self.header.columns;
        let mut inside = true;
        let mut add = |found: &mut Set, column| inside &= found.try_add(column);
        if row.by_suffix {
            let lists = match wanted.suffix {
                Some(suffix) => suffix as usize..suffix as usize + 1,
                None => 0..256,
            };
            for suffix in lists {
                let list = self.list(row, suffix, touched)?;
                match bitmap_of(list, columns) {
                    Some(bitmap) => found.update_from(bitmap, |a, b| a | b),
                    None => read_list(list, columns, |column| {
                        add(found, column);
                        Ok(())
                    })?,
                }
            }
        } else {
            let bytes = self.read(row.offset, row.len, touched)?;
            let mut each = |column| add(found, column);
            for_entry_len!(self.header.row_bits, columns, scan(bytes, wanted, &mut each));
        }
        match inside {
            true => Ok(()),
            false => Err(Error::Corrupt("column out of range")),
        }
    }

    /// The list of a suffix in a row sorted by suffix.
    fn list(&self, row: Row, suffix: usize, touched: &mut Touched) -> Result<&[u8]> {
        let ends = self.read(row.offset + 4 * suffix as u64, 8, touched)?;
        let list = list_extent(ends, row.len)?;
        self.read(row.offset + list.offset, list.len, touched)
    }

    /// Which tiles have the three-byte value of a place: a bit per tile.
    pub(crate) fn tile_row(&self, place: u32, touched: &mut Touched) -> Result<&[u8]> {
        let len = tile_row_len(self.header.tiles) as u64;
        self.section(Section::Tiles, u64::from(row_of(place)) * len, len, touched)
    }

    /// The file of each tile, four bytes each.
    pub(crate) fn tile_files(&self, touched: &mut Touched) -> Result<&[u8]> {
        self.section(Section::TileFiles, 0, 4 * u64::from(self.header.tiles), touched)
    }

    /// The columns that end in the three bytes of a place, four bytes each
    /// behind four of the row number.
    pub(crate) fn tails(&self, rows: Range<u32>, touched: &mut Touched) -> Result<&[u8]> {
        let count = self.header.section(Section::Tails).len / 8;
        let mut find = |row: u32| -> Result<u64> {
            let (mut from, mut to) = (0, count);
            while from < to {
                let middle = (from + to) / 2;
                match le32(self.section(Section::Tails, 8 * middle, 4, touched)?) < row {
                    true => from = middle + 1,
                    false => to = middle,
                }
            }
            Ok(from)
        };
        let (from, to) = (find(rows.start)?, find(rows.end)?);
        self.section(Section::Tails, 8 * from, 8 * to.saturating_sub(from), touched)
    }

    /// The files of a unit, four bytes each.
    pub(crate) fn unit_files(&self, unit: u32, touched: &mut Touched) -> Result<&[u8]> {
        let starts = UNITS_HEADER_LEN as u64;
        let at = starts + 8 * u64::from(unit);
        let bounds = self.section(Section::Units, at, 16, touched)?;
        let (from, to) = (le64(bounds), le64(&bounds[8..]));
        let files = starts + 8 * (u64::from(self.header.columns) + 1);
        let bad = Error::Corrupt("files of a unit");
        let bytes = to.checked_sub(from).and_then(|count| count.checked_mul(4));
        let at = from.checked_mul(4).and_then(|at| at.checked_add(files));
        let (Some(at), Some(bytes)) = (at, bytes) else {
            return Err(bad);
        };
        self.section(Section::Units, at, bytes, touched)
    }

    /// Checks every page against its checksum, and those against the
    /// digest: whether the file is what was written. So for a fast copy in use.
    pub fn verify_checksums(&self) -> Result<()> {
        const STEP: u64 = 16 << 20;
        let end = self.header.section(Section::SumSums).offset;
        for offset in (PAGE_U64..end).step_by(STEP as usize) {
            let len = STEP.min(end - offset);
            self.prefetch(offset, len);
            for page in offset / PAGE_U64..(offset + len) / PAGE_U64 {
                self.check_page(page)?;
                if self.fast.is_some() && page * PAGE_U64 >= self.header.tables_start() {
                    self.check_sum(page, &self.map[page as usize * PAGE..][..PAGE])?;
                }
            }
            self.release(offset, len);
        }
        Ok(())
    }

    /// Checks the checksums, and that everything points to where it may.
    pub fn verify(&self) -> Result<()> {
        self.verify_checksums()?;
        let mut entries = 0;
        let all = Wanted { row_low: None, suffix: None };
        let mut found = Set::none(self.header.columns);
        for partition in 0..PARTITIONS {
            let numbers = partition * PARTITION_ROWS..(partition + 1) * PARTITION_ROWS;
            for group in self.groups(numbers.clone()) {
                group?.1.each(|_, row| {
                    entries += u64::from(row.count);
                    self.columns(row, all, &mut Touched::default(), &mut found)
                })?;
            }
            let runs = self.runs(numbers)?;
            runs.iter().for_each(|run| self.release(run.offset, run.len));
        }
        if entries != self.header.entries {
            return Err(Error::Corrupt("number of entries"));
        }
        let (files, columns) = (self.header.files, self.header.columns);
        found.update(&Set::all(columns), |found, all| found & !all);
        if !found.is_empty() {
            return Err(Error::Corrupt("column out of range"));
        }
        let mut touched = Touched::default();
        let within = |ids: &[u8], end: u32| ids.chunks_exact(4).all(|id| le32(id) < end);
        if !within(self.tile_files(&mut touched)?, files) {
            return Err(Error::Corrupt("file of a tile"));
        }
        let tails = self.tails(0..u32::MAX, &mut touched)?;
        let sorted =
            tails.as_chunks::<8>().0.is_sorted_by_key(|tail| (le32(tail), le32(&tail[4..])));
        if !sorted || tails.chunks_exact(8).any(|tail| le32(&tail[4..]) >= columns) {
            return Err(Error::Corrupt("tails"));
        }
        for unit in 0..self.units.map_or(0, |units| units.count) {
            let ids = self.unit_files(unit, &mut touched)?;
            if ids.is_empty() || !within(ids, files) {
                return Err(Error::Corrupt("files of a unit"));
            }
        }
        Ok(())
    }

    pub fn capabilities(&self) -> u32 {
        self.header.capabilities()
    }

    pub fn file_count(&self) -> u32 {
        self.header.files
    }

    /// How many stretches of packed files have a tile.
    pub fn tile_count(&self) -> u32 {
        self.header.tiles
    }

    /// The entries of all rows.
    pub fn entry_count(&self) -> u64 {
        self.header.entries
    }

    /// What the rows hold instead of files, if the segment is chunked.
    pub fn units(&self) -> Option<Units> {
        self.units
    }

    /// The size of the segment file.
    pub fn byte_len(&self) -> usize {
        self.map.len()
    }

    pub fn has_fast_copy(&self) -> bool {
        self.fast.is_some()
    }

    /// Stands for the whole content of the segment.
    pub fn digest(&self) -> [u8; 32] {
        self.header.digest
    }

    /// Names what the segment was made from.
    pub(crate) fn source(&self) -> [u8; 32] {
        self.header.source
    }

    pub fn sections(&self) -> &[Extent] {
        &self.header.sections
    }

    pub fn file(&self, file: u32) -> Result<FileEntry> {
        let mut touched = Touched::default();
        let sha256 = self.section(Section::Hashes, 32 * u64::from(file), 32, &mut touched)?;
        Ok(FileEntry {
            catalog_id: self.catalog_id(file, &mut touched)?,
            size: self.size(file, &mut touched)?,
            sha256: sha256.try_into().unwrap(),
        })
    }

    pub(crate) fn catalog_id(&self, file: u32, touched: &mut Touched) -> Result<u64> {
        Ok(le64(self.section(Section::CatalogIds, 8 * u64::from(file), 8, touched)?))
    }

    pub(crate) fn size(&self, file: u32, touched: &mut Touched) -> Result<u64> {
        Ok(le64(self.section(Section::Sizes, 8 * u64::from(file), 8, touched)?))
    }

    /// Writes the fast copy of the segment at `path` into `fast_dir`: its
    /// header and everything but the rows and tiles. It appears at
    /// its path, which is returned, only when it is complete.
    pub fn write_fast_copy(path: &Path, fast_dir: &Path) -> Result<PathBuf> {
        let segment = Self::open(path)?;
        let copy = fast_copy_path(path, fast_dir)?;
        let mut temporary = OsString::from(&copy);
        temporary.push(format!(".{}.tmp", std::process::id()));
        let write = || -> Result<()> {
            let mut file = File::create(&temporary)?;
            file.write_all(&segment.map[..PAGE])?;
            let end = segment.header.section(Section::SumSums).offset;
            for offset in (segment.header.tables_start()..end).step_by(1 << 20) {
                let len = (end - offset).min(1 << 20);
                file.write_all(segment.read(offset, len, &mut Touched::default())?)?;
            }
            file.write_all(&segment.map[end as usize..])?;
            file.sync_all()?;
            std::fs::rename(&temporary, &copy)?;
            Ok(File::open(beside(&copy))?.sync_all()?)
        };
        write().inspect_err(|_| drop(std::fs::remove_file(&temporary)))?;
        Ok(copy)
    }
}

fn is_long(count: u8) -> bool {
    u32::from(count) == COUNT_ESCAPE
}

/// Where in a row of `len` bytes sorted by suffix a list is, by the two
/// numbers for it in the row's table.
fn list_extent(ends: &[u8], len: u64) -> Result<Extent> {
    let (from, to) = (u64::from(le32(ends)), u64::from(le32(&ends[4..])));
    let table = SUFFIX_TABLE as u64;
    if from > to || table + to > len {
        return Err(Error::Corrupt("offsets of a row"));
    }
    Ok(Extent { offset: table + from, len: to - from })
}

/// The list of a suffix in a whole row sorted by suffix.
pub(crate) fn list_in(row: &[u8], suffix: usize) -> Result<&[u8]> {
    let ends = row.get(4 * suffix..4 * suffix + 8).ok_or(Error::Corrupt("offsets of a row"))?;
    let list = list_extent(ends, row.len() as u64)?;
    Ok(&row[list.offset as usize..][..list.len as usize])
}

/// Calls `each` for the columns of a row's entries that are wanted.
fn scan<const SMALL: bool, const LEN: usize>(
    bytes: &[u8],
    wanted: Wanted,
    each: &mut impl FnMut(u32),
) {
    for entry in bytes.as_chunks::<LEN>().0 {
        let (row_low, column) = read_entry::<SMALL, LEN>(entry);
        if wanted.suffix.is_none_or(|suffix| suffix == entry[0])
            && (!SMALL || wanted.row_low.is_none_or(|low| low == row_low))
        {
            each(column);
        }
    }
}
