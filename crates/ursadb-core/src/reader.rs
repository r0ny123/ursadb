//! Reads a segment from its mapping, checking each page when it is first used.

use crate::input::named;
use crate::layout::*;
use crate::output::Buffer;
use crate::set::Set;
use crate::units::{Chunking, UNITS_HEADER_LEN};
use crate::workdir::beside;
use crate::{Error, FileEntry, Form, Result};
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

/// The rows of a group.
pub(crate) struct Group {
    /// The directory's byte for each.
    pub sizes: [u8; GROUP_ROWS],
    /// Where the next short one is: they follow each other.
    pub short: u64,
    pub long: std::vec::IntoIter<Row>,
}

impl Group {
    /// The row with this place in the group, and entries of this length. They
    /// must be asked for one after another.
    #[inline(always)]
    pub fn next(&mut self, nth: usize, entry_len: usize) -> Row {
        let size = self.sizes[nth];
        if is_long(size) {
            return self.long.next().unwrap_or_default();
        }
        let len = u64::from(size) * entry_len as u64;
        let offset = self.short;
        self.short = offset.saturating_add(len);
        Row { offset, len, count: size.into(), sorted: false }
    }
}

/// What is known of the entries to take from a row, if anything: the first
/// and the second byte of their value and, for a small segment, the low bits
/// of the number.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Wanted(u32);

impl Wanted {
    pub fn new(bytes: [Option<u8>; SMALL_VALUE]) -> Self {
        // One number is quick to sort by: nine bits for each.
        let code = |byte: Option<u8>| byte.map_or(0, |byte| 0x100 | u32::from(byte));
        Self(bytes.into_iter().fold(0, |codes, byte| codes << 9 | code(byte)))
    }

    pub fn byte(self, nth: usize) -> Option<u8> {
        let code = self.0 >> (9 * (SMALL_VALUE - 1 - nth));
        (code & 0x100 != 0).then_some(code as u8)
    }
}

/// Where the fast copy of the segment at `path` lives in `fast_dir`.
fn fast_copy_path(path: &Path, fast_dir: &Path) -> Result<PathBuf> {
    let name = path.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut name = OsString::from(name);
    name.push(".fast");
    Ok(fast_dir.join(name))
}

fn map(path: &Path) -> Result<Mmap> {
    // SAFETY: segments are never written to once they are in place. What the
    // bytes are does not matter: they are only read as slices of bytes.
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
            let mut asked = false;
            for page in pages.clone() {
                let seen = self.intact[page as usize / 64].load(Ordering::Relaxed);
                if seen >> (page % 64) & 1 == 0 {
                    // Once is enough, and it costs time for every page.
                    if page + 1 < pages.end && !std::mem::replace(&mut asked, true) {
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
            false => Err(Error::Checksum(format!("page {page} of {}", self.path.display()))),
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

    /// Asks for what look-ups of these numbers read first: their pages of the
    /// directory or, if those are many, all of it, which a disk reads in one go.
    pub(crate) fn prefetch_directory(&self, numbers: &[u32]) {
        let directory = self.header.section(Section::Directory);
        let shift = LARGE_ROW_BITS - self.header.row_bits;
        let page = |number: &u32| {
            let group = u64::from(number >> shift) / GROUP_ROWS as u64;
            (directory.offset + group * GROUP_LEN as u64) / PAGE_U64
        };
        let mut pages: Vec<_> = numbers.iter().map(page).collect();
        pages.sort_unstable();
        pages.dedup();
        if pages.len() as u64 * FEW_PAGES * PAGE_U64 > directory.len {
            let long = self.header.section(Section::Long);
            self.prefetch(directory.offset, long.offset + long.len - directory.offset);
        } else {
            pages.iter().for_each(|page| self.prefetch(page * PAGE_U64, PAGE_U64));
        }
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
            let first = self.long_rows_before(groups.start)?;
            let rows = self.long_rows_before(groups.end)?.saturating_sub(first);
            let long = (self.header.section(Section::Long).offset, LONG_LEN as u64);
            self.release(long.0 + first * long.1, rows * long.1);
            let directory = self.header.section(Section::Directory).offset;
            let len = |groups: usize| (groups * GROUP_LEN) as u64;
            self.release(directory + len(groups.start), len(groups.len()));
        }
        Ok(())
    }

    /// How many long rows the groups before this one have.
    fn long_rows_before(&self, group: usize) -> Result<u64> {
        if group << GROUP_ROWS.ilog2() == 1 << self.header.row_bits {
            return Ok(self.header.section(Section::Long).len / LONG_LEN as u64);
        }
        Ok(le32(&self.group_entry(group, &mut Touched::default())?[8..]).into())
    }

    fn group_entry(&self, group: usize, touched: &mut Touched) -> Result<&[u8]> {
        let at = (group * GROUP_LEN) as u64;
        self.section(Section::Directory, at, GROUP_LEN as u64, touched)
    }

    /// How many rows of the segment the numbers up to this one have.
    fn row_of_number(&self, number: usize) -> usize {
        number >> (LARGE_ROW_BITS - self.header.row_bits)
    }

    /// About how many entries the row for a number has, by its directory.
    pub(crate) fn size_byte(&self, number: u32, touched: &mut Touched) -> Result<u8> {
        let row = self.row_of_number(number as usize);
        let at = row / GROUP_ROWS * GROUP_LEN + 12 + row % GROUP_ROWS;
        Ok(self.section(Section::Directory, at as u64, 1, touched)?[0])
    }

    /// Finds the row for a number.
    pub(crate) fn row(&self, number: u32, touched: &mut Touched) -> Result<Row> {
        let row = self.row_of_number(number as usize);
        let (group, nth) = (row / GROUP_ROWS, row % GROUP_ROWS);
        let (place, sizes) = self.group_entry(group, touched)?.split_at(12);
        let entry_len = |value_len: u8| usize::from(value_len) + id_width(self.header.columns);
        let value_lens = value_lens(self.header.row_bits, group);
        if is_long(sizes[nth]) {
            let before = sizes[..nth].iter().filter(|&&size| is_long(size)).count();
            let record = u64::from(le32(&place[8..])) + before as u64;
            return self.long_row(record, entry_len(value_lens[nth]), touched);
        }
        let len = |(&size, value_len): (&u8, u8)| match is_long(size) {
            true => 0,
            false => usize::from(size) * entry_len(value_len),
        };
        let before: usize = sizes[..nth].iter().zip(value_lens).map(len).sum();
        let len = len((&sizes[nth], value_lens[nth])) as u64;
        let offset = le64(place).saturating_add(before as u64);
        Ok(Row { offset, len, count: sizes[nth].into(), sorted: false })
    }

    /// Finds the rows of a group, whose values have these lengths. Their
    /// offsets are what `place` makes of an offset in the segment and the
    /// length of a long row, or 0 for all short ones.
    pub(crate) fn group(
        &self,
        group: usize,
        value_lens: &[u8; GROUP_ROWS],
        place: impl Fn(u64, u64) -> Result<u64>,
    ) -> Result<Group> {
        let mut touched = Touched::default();
        let (start, sizes) = self.group_entry(group, &mut touched)?.split_at(12);
        let sizes: [u8; GROUP_ROWS] = sizes.try_into().unwrap();
        let (mut long, mut record) = (Vec::new(), u64::from(le32(&start[8..])));
        if sizes.iter().fold(0, |all, size| all | size) >= LONG_ENTRIES as u8 {
            for (_, value_len) in sizes.iter().zip(value_lens).filter(|(&size, _)| is_long(size)) {
                let entry_len = usize::from(*value_len) + id_width(self.header.columns);
                let row = self.long_row(record, entry_len, &mut touched)?;
                long.push(Row { offset: place(row.offset, row.len)?, ..row });
                record += 1;
            }
        }
        Ok(Group { sizes, short: place(le64(start), 0)?, long: long.into_iter() })
    }

    /// The long row with this record.
    fn long_row(&self, record: u64, entry_len: usize, touched: &mut Touched) -> Result<Row> {
        let len = LONG_LEN as u64;
        let record = self.section(Section::Long, record * len, len, touched)?;
        let row = Row::decode(record.try_into().unwrap());
        let right = match row.sorted {
            // A number takes two bits at least.
            true => self.header.row_bits == LARGE_ROW_BITS && row.count <= 4 * row.len,
            false => row.count.checked_mul(entry_len as u64) == Some(row.len),
        };
        match right {
            true => Ok(row),
            false => Err(Error::Corrupt("length of a row")),
        }
    }

    /// The groups of the rows that stand for these numbers.
    pub(crate) fn groups(&self, numbers: &Range<usize>) -> Range<usize> {
        let end = self.row_of_number(numbers.end).div_ceil(GROUP_ROWS);
        self.row_of_number(numbers.start) / GROUP_ROWS..end
    }

    /// Where the rows that stand for these numbers lie, whole groups: a few
    /// stretches in the order of the file.
    pub(crate) fn runs(&self, numbers: Range<usize>) -> Result<Vec<Extent>> {
        let id_width = id_width(self.header.columns);
        let (mut rows, mut touched) = (Vec::new(), Touched::default());
        let groups = self.groups(&numbers);
        for group in groups.clone() {
            let value_lens = value_lens(self.header.row_bits, group);
            let (offset, sizes) = self.group_entry(group, &mut touched)?.split_at(12);
            // All together are less than 2^16 bytes.
            let short = |(&size, value_len): (&u8, u8)| match is_long(size) {
                true => 0,
                false => u16::from(size) * u16::from(value_len + id_width as u8),
            };
            let len = sizes.iter().zip(value_lens).map(short).sum::<u16>().into();
            add_extent(&mut rows, Extent { offset: le64(offset), len });
        }
        let first = self.long_rows_before(groups.start)?;
        let len = self.long_rows_before(groups.end)?.saturating_sub(first);
        let long = LONG_LEN as u64;
        for record in
            self.section(Section::Long, first * long, len * long, &mut touched)?.as_chunks().0
        {
            let row = Row::decode(record);
            add_extent(&mut rows, Extent { offset: row.offset, len: row.len });
        }
        // Long rows are behind short ones.
        rows.sort_unstable_by_key(|row| row.offset);
        let mut runs = Vec::new();
        rows.into_iter().for_each(|row| add_extent(&mut runs, row));
        Ok(runs)
    }

    /// Appends these stretches to `out`, but does not read them by way of the
    /// mapping: taking back its memory costs all threads time.
    /// All pages are checked.
    pub(crate) fn load(&self, runs: &[Extent], out: &mut Buffer) -> Result<()> {
        let named = named(&self.path, Form::Raw);
        // Opened anew: a process may only have so many files open.
        let file = File::open(&self.path).map_err(&named)?;
        for run in runs {
            // Rows are never the end of the file, so this is also in memory.
            self.at(run.offset, run.len)?;
            let start = out.len();
            let first = run.offset / PAGE_U64;
            let end = (run.offset + run.len).next_multiple_of(PAGE_U64);
            out.resize(start + (end - first * PAGE_U64) as usize)?;
            let bytes = &mut out.bytes()[start..];
            file.read_exact_at(bytes, first * PAGE_U64).map_err(&named)?;
            for (page, bytes) in (first..).zip(bytes.chunks_exact(PAGE)) {
                self.check_sum(page, bytes)?;
            }
            let skip = (run.offset % PAGE_U64) as usize;
            bytes.copy_within(skip..skip + run.len as usize, 0);
            out.resize(start + run.len as usize)?;
        }
        Ok(())
    }

    /// How many bytes of a value the entries of the row for a number have.
    pub(crate) fn value_len(&self, number: u32) -> usize {
        match self.header.row_bits {
            SMALL_ROW_BITS => SMALL_VALUE,
            _ => Sides::of(bytes_of(number)).count(),
        }
    }

    /// Adds the columns in a row's wanted entries to `found`. Those outside of
    /// `among` may be left out.
    pub(crate) fn columns(
        &self,
        row: Row,
        value_len: usize,
        wanted: Wanted,
        among: Range<u64>,
        touched: &mut Touched,
        found: &mut Set,
    ) -> Result<()> {
        let mut inside = true;
        if row.sorted {
            inside = self.sorted_columns(row, value_len, wanted, among, touched, found)?;
        } else {
            let bytes = self.read(row.offset, row.len, touched)?;
            let mut each = |column| inside &= found.try_add(column, 1);
            match value_len + id_width(self.header.columns) {
                3 => scan::<3>(bytes, value_len, wanted, &mut each),
                4 => scan::<4>(bytes, value_len, wanted, &mut each),
                5 => scan::<5>(bytes, value_len, wanted, &mut each),
                6 => scan::<6>(bytes, value_len, wanted, &mut each),
                _ => scan::<7>(bytes, value_len, wanted, &mut each),
            }
        }
        match inside {
            true => Ok(()),
            false => Err(Error::Corrupt("column out of range")),
        }
    }

    /// Does that for a sorted row. Returns whether all columns were ones
    /// there can be.
    fn sorted_columns(
        &self,
        row: Row,
        value_len: usize,
        wanted: Wanted,
        among: Range<u64>,
        touched: &mut Touched,
        found: &mut Set,
    ) -> Result<bool> {
        let id_bits = id_bits(self.header.columns);
        let ids = (1 << id_bits) - 1;
        let mut inside = true;
        let read = |range: Range<u64>| {
            let offset = row.offset.saturating_add(range.start);
            self.read(offset, range.end.saturating_sub(range.start), touched)
        };
        let mut numbers = Numbers::new(row.len, row.count, read)?;
        let mut find = |numbers_of: Range<u64>| {
            numbers.find(numbers_of, |number, bits| {
                let id = number & ids;
                if bits == 1 || id + 63 <= ids {
                    inside &= found.try_add(id as u32, bits);
                    return;
                }
                // These go on with the next value.
                for bit in (0..64).filter(|bit| bits >> bit & 1 != 0) {
                    inside &= found.try_add(((number + bit) & ids) as u32, 1);
                }
            })
        };
        // The known bytes, from the top one on, and how many are behind them.
        let [first, second] = [0, 1].map(|nth| wanted.byte(nth).map(u64::from));
        let mut value = |value: u64| {
            let start = value << id_bits;
            find(start + among.start..start + among.end)
        };
        match (value_len, first, second) {
            (1, Some(first), _) => value(first)?,
            (2, Some(first), Some(second)) => value(first << 8 | second)?,
            (2, None, Some(second)) => {
                (0..256).try_for_each(|first| value(first << 8 | second))?;
            }
            (2, Some(first), None) => find(first << 8 << id_bits..(first + 1) << 8 << id_bits)?,
            _ => find(0..1 << (8 * value_len as u32 + id_bits))?,
        }
        Ok(inside)
    }

    /// Which tiles have the three bytes of a row: a bit per tile.
    pub(crate) fn tile_row(&self, number: u32, touched: &mut Touched) -> Result<&[u8]> {
        let len = tile_row_len(self.header.tiles) as u64;
        self.section(Section::Tiles, u64::from(number) * len, len, touched)
    }

    /// The file of each tile, four bytes each.
    pub(crate) fn tile_files(&self, touched: &mut Touched) -> Result<&[u8]> {
        self.section(Section::TileFiles, 0, 4 * u64::from(self.header.tiles), touched)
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
        let mut found = Set::none(self.header.columns);
        for partition in 0..PARTITIONS {
            let numbers = partition * PARTITION_ROWS..(partition + 1) * PARTITION_ROWS;
            for group in self.groups(&numbers) {
                let value_lens = value_lens(self.header.row_bits, group);
                let mut rows = self.group(group, &value_lens, |offset, _| Ok(offset))?;
                for (nth, value_len) in value_lens.into_iter().enumerate() {
                    let id_width = id_width(self.header.columns);
                    let row = rows.next(nth, usize::from(value_len) + id_width);
                    if value_len == 0 && row.count > 0 {
                        return Err(Error::Corrupt("entries in a row without any"));
                    }
                    entries += row.count;
                    let (all, touched) = (Wanted::default(), &mut Touched::default());
                    let among = 0..self.header.columns.into();
                    self.columns(row, value_len.into(), all, among, touched, &mut found)?;
                }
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
        let catalog_id = self.catalog_id(file, &mut touched)?;
        Ok(FileEntry { catalog_id, size: self.size(file, &mut touched)? })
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

/// So many times as many pages as a query needs of the directory are read at
/// once rather than each by itself. A disk without moving parts reads 20 MB
/// about as fast as every eighth page of them.
const FEW_PAGES: u64 = 8;

/// Adds an extent that is not before the last one, or makes that longer.
fn add_extent(extents: &mut Vec<Extent>, extent: Extent) {
    let end = extent.offset.saturating_add(extent.len);
    match extents.last_mut() {
        _ if extent.len == 0 => {}
        Some(last) if (last.offset..=last.offset + last.len).contains(&extent.offset) => {
            last.len = last.len.max(end - last.offset);
        }
        _ => extents.push(Extent { len: end - extent.offset, ..extent }),
    }
}

/// Calls `each` for the columns of those entries of `LEN` bytes that start
/// with the wanted ones.
fn scan<const LEN: usize>(
    bytes: &[u8],
    value_len: usize,
    wanted: Wanted,
    each: &mut impl FnMut(u32),
) {
    // As many entries at a time as 64 bytes have, and a bit where each starts.
    let whole = 64 / LEN * LEN;
    let starts = (0..whole).step_by(LEN).fold(0u64, |starts, at| starts | 1 << at);
    let ids = (1 << (8 * (LEN - value_len))) - 1;
    let mut rest = bytes;
    while !rest.is_empty() {
        let len = whole.min(rest.len());
        let mut padded = [0; 72];
        let block = rest.first_chunk().unwrap_or_else(|| {
            padded[..len].copy_from_slice(&rest[..len]);
            &padded
        });
        let mut hits = starts & u64::MAX >> (64 - len);
        for nth in 0..value_len {
            hits &= wanted.byte(nth).map_or(u64::MAX, |byte| places_of(byte, block) >> nth);
        }
        while hits != 0 {
            let entry = le64(&block[hits.trailing_zeros() as usize..]);
            each((entry >> (8 * value_len) & ids) as u32);
            hits &= hits - 1;
        }
        rest = &rest[len..];
    }
}

/// A bit for each of the first 64 bytes that is this one.
#[inline(always)]
fn places_of(byte: u8, bytes: &[u8; 72]) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        let places = |at: usize| {
            // SAFETY: every x86-64 processor has these, and 16 bytes are there.
            let equal = unsafe {
                let some = _mm_loadu_si128(bytes[at..at + 16].as_ptr().cast());
                _mm_movemask_epi8(_mm_cmpeq_epi8(some, _mm_set1_epi8(byte as i8)))
            };
            (equal as u64) << at
        };
        places(0) | places(16) | places(32) | places(48)
    }
    #[cfg(not(target_arch = "x86_64"))]
    bytes[..64].iter().rev().fold(0, |places, &other| places << 1 | u64::from(other == byte))
}
