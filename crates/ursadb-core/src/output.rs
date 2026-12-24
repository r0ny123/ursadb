//! Writes a segment: rows and tiles from many threads, then the tables that
//! find them, then the header that makes the file one.

use crate::layout::*;
use crate::units::Chunking;
use crate::{Error, FileEntry, Result};
use memmap2::MmapMut;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// How much is written at once.
pub(crate) const WRITE: usize = 8 << 20;

const HUGE_PAGE: usize = 2 << 20;

/// Bytes that start at a page boundary, as writes past the page cache need,
/// and in huge pages, which makes those faster.
#[derive(Default)]
pub(crate) struct Buffer {
    map: Option<MmapMut>,
    len: usize,
}

impl Buffer {
    pub fn len(&self) -> usize {
        self.len
    }

    /// Changes the length. What a longer buffer gains is not cleared.
    pub fn resize(&mut self, len: usize) {
        let capacity = self.map.as_ref().map_or(0, |map| map.len());
        if len > capacity {
            // Room for a write and what goes over it, most often once and for
            // all: memory that nobody touches is free.
            let capacity = len.max(2 * capacity.max(WRITE)).next_multiple_of(HUGE_PAGE);
            let mut map = MmapMut::map_anon(capacity).expect("memory for a buffer");
            #[cfg(target_os = "linux")]
            let _ = map.advise(memmap2::Advice::HugePage);
            map[..self.len].copy_from_slice(self.bytes());
            self.map = Some(map);
        }
        self.len = len;
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        self.map.as_mut().map_or(&mut [], |map| &mut map[..self.len])
    }

    pub fn extend(&mut self, bytes: &[u8]) {
        let start = self.len;
        self.resize(start + bytes.len());
        self.bytes()[start..].copy_from_slice(bytes);
    }

    fn pad(&mut self) {
        let start = self.len;
        self.resize(start.next_multiple_of(PAGE));
        self.bytes()[start..].fill(0);
    }
}

/// The file being written. Threads append to it at the same time; each
/// append is one stretch of whole pages.
pub(crate) struct Output {
    file: File,
    end: AtomicU64,
    /// Per write, its first page and the checksums of its pages.
    sums: Mutex<Vec<(u64, Vec<u32>)>>,
}

impl Output {
    pub fn create(path: &Path) -> io::Result<Self> {
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(target_os = "linux")]
        let file = options.clone().custom_flags(libc::O_DIRECT).open(path);
        #[cfg(not(target_os = "linux"))]
        let file = options.open(path);
        // Not every filesystem can write past the page cache.
        let file = file.or_else(|_| options.custom_flags(0).open(path))?;
        Ok(Self { file, end: AtomicU64::new(PAGE_U64), sums: Mutex::default() })
    }

    /// Sets the next `len` bytes, whole pages, aside for `write_at`.
    pub fn reserve(&self, len: u64) -> u64 {
        self.end.fetch_add(len, Ordering::Relaxed)
    }

    pub fn write_at(&self, buffer: &mut Buffer, offset: u64) -> io::Result<()> {
        buffer.pad();
        let bytes = buffer.bytes();
        let sums = bytes.chunks_exact(PAGE).map(crc32c::crc32c).collect();
        self.sums.lock().unwrap().push((offset / PAGE_U64, sums));
        self.file.write_all_at(bytes, offset)
    }

    /// Writes the buffer at the end, empties it, and says where it went.
    pub fn append(&self, buffer: &mut Buffer) -> io::Result<u64> {
        buffer.pad();
        let offset = self.reserve(buffer.len() as u64);
        self.write_at(buffer, offset)?;
        buffer.resize(0);
        Ok(offset)
    }

    /// The checksums of the pages from `first` to the end.
    fn sums_from(&self, first: u64) -> Vec<u32> {
        let end = self.end.load(Ordering::Relaxed) / PAGE_U64;
        let mut all = vec![0; (end - first) as usize];
        for (page, sums) in self.sums.lock().unwrap().iter().filter(|(page, _)| *page >= first) {
            all[(page - first) as usize..][..sums.len()].copy_from_slice(sums);
        }
        all
    }
}

/// The directory of one partition's rows.
#[derive(Default)]
pub(crate) struct Directory {
    partition: usize,
    entries: u64,
    counts: Vec<u8>,
    /// Per group, its offset in the file and the long records before it.
    groups: Vec<(u64, u32)>,
    long: Vec<(u32, u32)>,
}

/// One thread's writer of rows, whole partitions at a time.
pub(crate) struct RowWriter<'a> {
    output: &'a Output,
    columns: u32,
    row_bits: u32,
    /// Whether the rows are put together from those of other segments, which
    /// is worth the time to code the ids of long ones as gaps.
    merges: bool,
    buffer: Buffer,
    /// The lists of a long row, kept for their memory.
    lists: Vec<u8>,
    directories: Vec<Directory>,
    /// The groups in the buffer: they get their offsets when it is written.
    waiting: Vec<(usize, usize)>,
}

/// The entries of one partition by the low 12 bits of their row's number.
pub(crate) struct Entries<'a> {
    pub counts: &'a [u64; PARTITION_ROWS],
    /// Where the entries of each start in `bytes`, in entries, and where the
    /// last ones end. Only a row that gets sorted by suffix may have fewer
    /// there than its count.
    pub starts: &'a [usize; PARTITION_ROWS + 1],
    pub bytes: &'a [u8],
}

/// The length of an entry: its suffix, in a small segment also the low bits
/// of the row's number, and its id.
pub(crate) fn entry_len(row_bits: u32, columns: u32) -> usize {
    1 + usize::from(row_bits == SMALL_ROW_BITS) + id_width(columns)
}

/// Writes one entry of `LEN` bytes at `at`.
#[inline(always)]
pub(crate) fn put_entry<const SMALL: bool, const LEN: usize>(
    out: &mut [u8],
    at: usize,
    row_low: usize,
    suffix: u8,
    id: u32,
) {
    let head = u64::from(suffix) | (row_low as u64 & 63) << 8;
    let word = if SMALL { head | u64::from(id) << 16 } else { head & 0xff | u64::from(id) << 8 };
    out[at * LEN..][..LEN].copy_from_slice(&word.to_le_bytes()[..LEN]);
}

/// The low bits of the row's number, 0 in a large segment, and the id of an
/// entry of `LEN` bytes.
#[inline(always)]
pub(crate) fn read_entry<const SMALL: bool, const LEN: usize>(entry: &[u8; LEN]) -> (u8, u32) {
    let (mut id, from) = ([0; 4], 1 + usize::from(SMALL));
    id[..LEN - from].copy_from_slice(&entry[from..]);
    (if SMALL { entry[1] & 63 } else { 0 }, u32::from_le_bytes(id))
}

/// Calls `$function::<SMALL, LEN>` for these row bits and columns.
macro_rules! for_entry_len {
    ($row_bits:expr, $columns:expr, $function:ident $args:tt) => {
        match ($row_bits == $crate::layout::SMALL_ROW_BITS, $crate::layout::id_width($columns)) {
            (false, 2) => $function::<false, 3> $args,
            (false, 3) => $function::<false, 4> $args,
            (false, _) => $function::<false, 5> $args,
            (true, 2) => $function::<true, 4> $args,
            (true, 3) => $function::<true, 5> $args,
            (true, _) => $function::<true, 6> $args,
        }
    };
}
pub(crate) use for_entry_len;

impl<'a> RowWriter<'a> {
    pub fn new(output: &'a Output, columns: u32, row_bits: u32, merges: bool) -> Self {
        let (buffer, lists, directories, waiting) = Default::default();
        Self { output, columns, row_bits, merges, buffer, lists, directories, waiting }
    }

    /// Writes `rows` of `partition`, whole groups that follow those written
    /// before. In a merge, for a row that gets sorted by suffix, `more` is called with it
    /// and every suffix, to add columns that are not among the entries.
    pub fn partition(
        &mut self,
        partition: usize,
        rows: Range<usize>,
        entries: Entries,
        mut more: impl FnMut(usize, usize, &mut Vec<u32>) -> Result<()>,
    ) -> Result<()> {
        let len = entry_len(self.row_bits, self.columns);
        let bytes = |from: usize, to: usize| {
            &entries.bytes[len * entries.starts[from]..len * entries.starts[to]]
        };
        // How many of the counts make a row.
        let step = 1 << (LARGE_ROW_BITS - self.row_bits);
        if self.directories.last().is_none_or(|last| last.partition != partition) {
            self.directories.push(Directory { partition, ..Default::default() });
        }
        let nth = self.directories.len() - 1;
        for group in rows.step_by(GROUP_ROWS * step) {
            if self.buffer.len() >= WRITE {
                self.place()?;
            }
            let directory = &mut self.directories[nth];
            self.waiting.push((nth, directory.groups.len()));
            directory.groups.push((self.buffer.len() as u64, directory.long.len() as u32));
            let mut copied = group;
            for row in (group..group + GROUP_ROWS * step).step_by(step) {
                let count: u64 = entries.counts[row..row + step].iter().sum();
                let directory = &mut self.directories[nth];
                directory.counts.push(count.min(u64::from(COUNT_ESCAPE)) as u8);
                if step > 1 || count < u64::from(BY_SUFFIX_ENTRIES) {
                    directory.entries += count;
                    if count >= u64::from(COUNT_ESCAPE) {
                        directory.long.push((count as u32, count as u32 * len as u32));
                    }
                    continue;
                }
                self.buffer.extend(bytes(copied, row));
                copied = row + step;
                let long =
                    self.long_row(bytes(row, copied), |suffix, ids| more(row, suffix, ids))?;
                self.directories[nth].entries += u64::from(long.0);
                self.directories[nth].long.push(long);
            }
            self.buffer.extend(bytes(copied, group + GROUP_ROWS * step));
        }
        Ok(())
    }

    /// Writes a row sorted by suffix. Returns its long record.
    fn long_row(
        &mut self,
        entries: &[u8],
        mut more: impl FnMut(usize, &mut Vec<u32>) -> Result<()>,
    ) -> Result<(u32, u32)> {
        let (starts, mut sorted) =
            for_entry_len!(self.row_bits, self.columns, sort_by_suffix(entries));
        let (mut count, mut offsets, mut ids) = (0, vec![0], Vec::new());
        self.lists.clear();
        for suffix in 0..256 {
            let mut own = &mut sorted[starts[suffix]..starts[suffix + 1]];
            if self.merges {
                ids.clear();
                ids.extend_from_slice(own);
                more(suffix, &mut ids)?;
                own = &mut ids;
            }
            count += put_list(&mut self.lists, own, self.columns, self.merges) as u64;
            offsets.push(row_len(self.lists.len() as u64)?);
        }
        self.buffer.extend(&bytes_of(&offsets));
        self.buffer.extend(&self.lists);
        let len = row_len((SUFFIX_TABLE + self.lists.len()) as u64)?;
        Ok((u32::try_from(count).unwrap_or(u32::MAX), len | BY_SUFFIX))
    }

    /// Writes the buffer out.
    fn place(&mut self) -> Result<()> {
        let offset = self.output.append(&mut self.buffer)?;
        for (directory, group) in self.waiting.drain(..) {
            self.directories[directory].groups[group].0 += offset;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<Directory>> {
        self.place()?;
        Ok(self.directories)
    }
}

/// The columns of these entries sorted by suffix, in the order they had, and
/// where those of each suffix start.
fn sort_by_suffix<const SMALL: bool, const LEN: usize>(entries: &[u8]) -> ([usize; 257], Vec<u32>) {
    let entries = entries.as_chunks::<LEN>().0;
    let mut starts = [0; 257];
    entries.iter().for_each(|entry| starts[entry[0] as usize + 1] += 1);
    for suffix in 0..256 {
        starts[suffix + 1] += starts[suffix];
    }
    let (mut next, mut sorted) = (starts, vec![0; entries.len()]);
    for entry in entries {
        let slot = &mut next[entry[0] as usize];
        sorted[*slot] = read_entry::<SMALL, LEN>(entry).1;
        *slot += 1;
    }
    (starts, sorted)
}

/// The length of a row, if a long record can hold it.
fn row_len(bytes: u64) -> Result<u32> {
    let len = u32::try_from(bytes).ok().filter(|len| len & BY_SUFFIX == 0);
    len.ok_or(Error::Invalid("a row is too long for one segment"))
}

/// The words as the segment holds them, little-endian.
pub(crate) fn bytes_of(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// Takes a section's bytes, a piece at a time.
pub(crate) type Push<'a> = dyn FnMut(&[u8]) -> Result<()> + 'a;

/// Writes a section's bytes.
pub(crate) type Fill<'a> = dyn Fn(&mut Push) -> Result<()> + 'a;

/// What the tables of a segment are written from.
pub(crate) struct Tables<'a> {
    pub source: [u8; 32],
    pub files: u32,
    pub columns: u32,
    pub row_bits: u32,
    pub tiles: Extent,
    /// The file of each tile.
    pub tile_files: &'a [u32],
    pub directories: Vec<Directory>,
    pub file: &'a dyn Fn(u32) -> Result<FileEntry>,
    /// The tails whose three bytes have this top byte as a row number, each
    /// as row number << 32 | column, ascending.
    pub tails: &'a dyn Fn(u32) -> Result<Vec<u64>>,
    /// Writes the units section of a chunked segment.
    pub units: Option<&'a Fill<'a>>,
}

/// Appends sections one after another.
struct TableWriter<'a> {
    output: &'a Output,
    buffer: Buffer,
    start: u64,
    sections: [Extent; SECTIONS],
}

impl TableWriter<'_> {
    fn section(
        &mut self,
        section: Section,
        align: usize,
        fill: impl FnOnce(&mut Push) -> Result<()>,
    ) -> Result<()> {
        let padding = self.buffer.len().next_multiple_of(align) - self.buffer.len();
        self.push(&vec![0; padding])?;
        let offset = self.start + self.buffer.len() as u64;
        fill(&mut |bytes| self.push(bytes))?;
        let len = self.start + self.buffer.len() as u64 - offset;
        self.sections[section as usize] = Extent { offset, len };
        Ok(())
    }

    fn push(&mut self, mut bytes: &[u8]) -> Result<()> {
        while self.buffer.len() + bytes.len() >= WRITE {
            let (now, later) = bytes.split_at(WRITE - self.buffer.len());
            self.buffer.extend(now);
            bytes = later;
            self.flush()?;
        }
        self.buffer.extend(bytes);
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.output.append(&mut self.buffer)?;
        self.start = self.output.end.load(Ordering::Relaxed);
        Ok(())
    }
}

impl Output {
    /// Writes the tables and the header, and syncs the file.
    pub fn finish(&self, mut tables: Tables) -> Result<()> {
        let start = self.end.load(Ordering::Relaxed);
        let mut writer = TableWriter {
            output: self,
            buffer: Buffer::default(),
            start,
            sections: Default::default(),
        };
        let rows_at = (tables.tiles.offset + tables.tiles.len).max(PAGE_U64);
        writer.sections[Section::Rows as usize] = Extent { offset: rows_at, len: start - rows_at };
        writer.sections[Section::Tiles as usize] = tables.tiles;
        tables.directories.sort_unstable_by_key(|directory| directory.partition);
        let directories = &tables.directories;
        writer.section(Section::Counts, PAGE, |push| {
            directories.iter().try_for_each(|directory| push(&directory.counts))
        })?;
        writer.section(Section::Groups, 8, |push| {
            let mut before = 0;
            for directory in directories {
                let mut groups = Vec::with_capacity(GROUP_LEN * directory.groups.len());
                for &(offset, long) in &directory.groups {
                    groups.extend(offset.to_le_bytes());
                    groups.extend((before + long).to_le_bytes());
                }
                push(&groups)?;
                before += directory.long.len() as u32;
            }
            Ok(())
        })?;
        writer.section(Section::Long, 8, |push| {
            directories.iter().flat_map(|directory| &directory.long).try_for_each(
                |&(count, len)| push(&[count.to_le_bytes(), len.to_le_bytes()].concat()),
            )
        })?;
        let (files, file) = (tables.files, tables.file);
        writer.section(Section::TileFiles, 8, |push| {
            tables.tile_files.iter().try_for_each(|file| push(&file.to_le_bytes()))
        })?;
        writer.section(Section::Sizes, 8, |push| {
            (0..files).try_for_each(|id| push(&file(id)?.size.to_le_bytes()))
        })?;
        writer.section(Section::CatalogIds, 8, |push| {
            (0..files).try_for_each(|id| push(&file(id)?.catalog_id.to_le_bytes()))
        })?;
        writer.section(Section::Hashes, 8, |push| {
            (0..files).try_for_each(|id| push(&file(id)?.sha256))
        })?;
        writer
            .section(Section::Units, 8, |push| tables.units.map_or(Ok(()), |units| units(push)))?;
        writer.section(Section::Tails, 8, |push| {
            for top in 0..256 {
                for tail in (tables.tails)(top)? {
                    push(&tail.rotate_left(32).to_le_bytes())?;
                }
            }
            Ok(())
        })?;
        writer.flush()?;
        let sums = self.sums_from(0);
        let sums_page = writer.start / PAGE_U64;
        writer.section(Section::PageSums, PAGE, |push| {
            sums.chunks(1 << 16).try_for_each(|sums| push(&bytes_of(sums)))
        })?;
        writer.flush()?;
        let sum_sums = bytes_of(&self.sums_from(sums_page));
        writer.section(Section::SumSums, PAGE, |push| push(&sum_sums))?;
        writer.flush()?;
        let mut header = Header {
            files,
            columns: tables.columns,
            tiles: tables.tile_files.len() as u32,
            row_bits: tables.row_bits,
            entries: directories.iter().map(|directory| directory.entries).sum(),
            chunked: tables.units.is_some(),
            sections: writer.sections,
            source: tables.source,
            digest: [0; 32],
        };
        let mut page = Buffer::default();
        page.extend(&header.encode(&sum_sums));
        self.write_at(&mut page, 0)?;
        let last = header.section(Section::SumSums);
        self.file.set_len(last.offset + last.len)?;
        Ok(self.file.sync_all()?)
    }
}

/// Writes the tiles, for each three-byte value a row with a bit per tile.
pub(crate) struct TileWriter<'a> {
    output: &'a Output,
    pub extent: Extent,
    /// The bytes of a row, and how many rows are written at once.
    width: usize,
    step: usize,
    next: AtomicUsize,
}

impl<'a> TileWriter<'a> {
    /// Sets aside the place of the tiles, which is before that of all rows.
    pub fn new(output: &'a Output, tiles: u32) -> Self {
        let width = tile_row_len(tiles);
        let len = (width << LARGE_ROW_BITS) as u64;
        // Rows come in multiples of 512, and of whole pages.
        let least = if width < PAGE { PAGE } else { 512 };
        let step = (WRITE / width.max(1)).next_multiple_of(least).clamp(least, 1 << LARGE_ROW_BITS);
        let extent = Extent { offset: output.reserve(len), len };
        Self { output, extent, width, step, next: AtomicUsize::new(0) }
    }

    /// Writes until no rows are left for this thread. `fill` is given the
    /// first of some rows and their bytes, all zero.
    pub fn run(&self, fill: impl Fn(usize, &mut [u8]) -> Result<()>) -> Result<()> {
        let mut buffer = Buffer::default();
        loop {
            let at = (self.next.fetch_add(self.step, Ordering::Relaxed) * self.width) as u64;
            if at >= self.extent.len {
                return Ok(());
            }
            let len = ((self.step * self.width) as u64).min(self.extent.len - at);
            buffer.resize(len as usize);
            buffer.bytes().fill(0);
            fill(at as usize / self.width, buffer.bytes())?;
            self.output.write_at(&mut buffer, self.extent.offset + at)?;
        }
    }
}

/// How many threads write what `workers` have: twice as many, because half of
/// them wait for the disk. A single one writes the same bytes every time.
pub(crate) fn writers(workers: usize) -> usize {
    if workers == 1 {
        1
    } else {
        2 * workers
    }
}

/// Runs `work` for every item, each on a thread of its own.
pub(crate) fn in_parallel<I: Send, T: Send>(
    items: impl Iterator<Item = I>,
    work: impl Fn(I) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    std::thread::scope(|scope| {
        let work = &work;
        let threads: Vec<_> = items.map(|item| scope.spawn(move || work(item))).collect();
        let results: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect();
        results.into_iter().collect()
    })
}

/// The start of a units section: how the files were cut, the number of
/// units, and the bytes of all files and of the distinct chunks.
pub(crate) fn unit_header(chunking: Chunking, units: u32, bytes: [u64; 2]) -> Vec<u8> {
    let words = chunking.words().map(u32::to_le_bytes);
    let longs = [u64::from(units), bytes[0], bytes[1]].map(u64::to_le_bytes);
    [words.concat(), longs.concat()].concat()
}
