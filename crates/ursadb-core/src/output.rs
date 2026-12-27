//! Writes a segment: rows and tiles from many threads, then the tables that
//! find them, then the header that makes the file one.

use crate::layout::*;
use crate::units::Chunking;
use crate::{FileEntry, Result};
use memmap2::MmapMut;
use std::fs::{File, OpenOptions};
use std::io;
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
    pub fn resize(&mut self, len: usize) -> io::Result<()> {
        let capacity = self.map.as_ref().map_or(0, |map| map.len());
        if len > capacity {
            // Room for a write and what goes over it, most often once and for
            // all: memory that nobody touches is free.
            let capacity = len.max(2 * capacity.max(WRITE)).next_multiple_of(HUGE_PAGE);
            let mut map = MmapMut::map_anon(capacity)?;
            #[cfg(target_os = "linux")]
            let _ = map.advise(memmap2::Advice::HugePage);
            map[..self.len].copy_from_slice(self.bytes());
            self.map = Some(map);
        }
        self.len = len;
        Ok(())
    }

    pub fn bytes(&mut self) -> &mut [u8] {
        self.map.as_mut().map_or(&mut [], |map| &mut map[..self.len])
    }

    pub fn extend(&mut self, bytes: &[u8]) -> io::Result<()> {
        let start = self.len;
        self.resize(start + bytes.len())?;
        self.bytes()[start..].copy_from_slice(bytes);
        Ok(())
    }

    fn pad(&mut self) -> io::Result<()> {
        let start = self.len;
        self.resize(start.next_multiple_of(PAGE))?;
        self.bytes()[start..].fill(0);
        Ok(())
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
        buffer.pad()?;
        let bytes = buffer.bytes();
        let sums = bytes.chunks_exact(PAGE).map(crc32c::crc32c).collect();
        self.sums.lock().unwrap().push((offset / PAGE_U64, sums));
        self.file.write_all_at(bytes, offset)
    }

    /// Writes the buffer at the end, empties it, and says where it went.
    pub fn append(&self, buffer: &mut Buffer) -> io::Result<u64> {
        buffer.pad()?;
        let offset = self.reserve(buffer.len() as u64);
        self.write_at(buffer, offset)?;
        buffer.resize(0)?;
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
    /// The entries of the groups, as if there were no other partition.
    groups: Vec<u8>,
    /// How many long rows these have.
    long_rows: u32,
    long: Vec<Row>,
    /// How many groups and long rows have a place in the file. The others
    /// are in the buffer, and what they have is their place in that.
    placed: (usize, usize),
}

impl Directory {
    /// Adds a group: where its short rows start in the buffer, and how many
    /// entries each row has.
    pub fn add_group(&mut self, start: usize, counts: &[u64; GROUP_ROWS]) {
        self.groups.extend((start as u64).to_le_bytes());
        self.groups.extend(self.long_rows.to_le_bytes());
        self.groups.extend(counts.map(size_byte));
        let short = counts.iter().filter(|&&count| count < LONG_ENTRIES);
        self.long_rows += GROUP_ROWS as u32 - short.clone().count() as u32;
        self.entries += short.sum::<u64>();
    }

    /// Adds the next of the groups' long rows, which may turn out to have
    /// fewer entries. `nth` is its place among the partition's rows.
    pub fn add_long(&mut self, nth: usize, row: Row) {
        let size = nth / GROUP_ROWS * GROUP_LEN + 12 + nth % GROUP_ROWS;
        self.groups[size] = size_byte(row.count.max(LONG_ENTRIES));
        self.entries += row.count;
        self.long.push(row);
    }
}

/// One thread's writer of rows, whole partitions at a time.
pub(crate) struct RowWriter<'a> {
    output: &'a Output,
    /// The rows that are not in the file yet.
    buffer: Buffer,
    directories: Vec<Directory>,
    /// How many of these are complete and have all rows in the file.
    done: usize,
}

impl<'a> RowWriter<'a> {
    pub fn new(output: &'a Output) -> Self {
        Self { output, buffer: Buffer::default(), directories: Vec::new(), done: 0 }
    }

    /// The buffer and the directory to add the next rows to, which are of
    /// this partition.
    pub fn next(&mut self, partition: usize) -> (&mut Buffer, &mut Directory) {
        if self.directories.last().is_none_or(|last| last.partition != partition) {
            self.directories.push(Directory { partition, ..Default::default() });
        }
        (&mut self.buffer, self.directories.last_mut().unwrap())
    }

    /// Writes the buffer if it is `full`, or in any case.
    pub fn flush(&mut self, full: bool) -> Result<()> {
        if full && self.buffer.len() < WRITE {
            return Ok(());
        }
        let offset = self.output.append(&mut self.buffer)?;
        for directory in &mut self.directories[self.done..] {
            for group in directory.groups.chunks_exact_mut(GROUP_LEN).skip(directory.placed.0) {
                let start = le64(group) + offset;
                group[..8].copy_from_slice(&start.to_le_bytes());
            }
            directory.long[directory.placed.1..].iter_mut().for_each(|row| row.offset += offset);
            directory.placed = (directory.groups.len() / GROUP_LEN, directory.long.len());
        }
        self.done = self.directories.len().saturating_sub(1);
        Ok(())
    }

    pub fn finish(mut self) -> Result<Vec<Directory>> {
        self.flush(false)?;
        Ok(self.directories)
    }
}

/// Writes an entry of `len` bytes, no more than twice `HALF`, by its first
/// and its last ones.
#[inline(always)]
pub(crate) fn put_entry<const HALF: usize>(out: &mut [u8], at: usize, len: usize, entry: u64) {
    let out = &mut out[at..at + len];
    out[..HALF].copy_from_slice(&entry.to_le_bytes()[..HALF]);
    let rest = entry >> (8 * (len - HALF));
    out[len - HALF..].copy_from_slice(&rest.to_le_bytes()[..HALF]);
}

/// Puts the numbers of a sorted row in order.
#[derive(Default)]
pub(crate) struct Sorter {
    pub numbers: Vec<u64>,
    spare: Vec<u64>,
}

impl Sorter {
    /// Sorts the numbers and drops repeats. Those with the same value, of
    /// `value_len` bytes above the bits of an id, are mostly in order.
    pub fn sort(&mut self, value_len: usize, id_bits: u32) -> &[u64] {
        for nth in 0..value_len as u32 {
            match self.numbers.len() {
                0..500 => deal::<2>(&self.numbers, id_bits + 8 * nth, &mut self.spare),
                _ => deal::<4>(&self.numbers, id_bits + 8 * nth, &mut self.spare),
            }
            std::mem::swap(&mut self.numbers, &mut self.spare);
        }
        // Closes the gaps that repeats leave on the way.
        let (mut kept, mut after, mut in_order) = (0, 0, true);
        for at in 0..self.numbers.len() {
            let number = self.numbers[at];
            self.numbers[kept] = number;
            in_order &= number + 1 >= after;
            kept += usize::from(number + 1 != after);
            after = number + 1;
        }
        self.numbers.truncate(kept);
        // A file that the end of a round cut keeps its low id in the next.
        if !in_order {
            self.numbers.sort_unstable();
            self.numbers.dedup();
        }
        &self.numbers
    }
}

/// Puts numbers in the order of their byte above so many bits, and the ones
/// where it is the same in the order they come in.
///
/// Those next to each other often have the same byte, and to add to what was
/// only just written takes longer. So this goes on in some `PLACES` by turns.
fn deal<const PLACES: usize>(numbers: &[u64], bits: u32, to: &mut Vec<u64>) {
    let byte = |number: u64| usize::from((number >> bits) as u8);
    let len = numbers.len() / PLACES;
    let (parts, rest) = numbers.split_at(PLACES * len);
    let parts: [_; PLACES] = std::array::from_fn(|nth| &parts[nth * len..][..len]);
    let mut next = [[0u32; 256]; PLACES];
    for at in 0..len {
        for (part, next) in parts.iter().zip(&mut next) {
            next[byte(part[at])] += 1;
        }
    }
    rest.iter().for_each(|&number| next[PLACES - 1][byte(number)] += 1);
    let mut start = 0;
    for byte in 0..256 {
        for next in &mut next {
            start += std::mem::replace(&mut next[byte], start);
        }
    }
    to.resize(numbers.len(), 0);
    let mut put = |next: &mut [u32; 256], number: u64| {
        let next = &mut next[byte(number)];
        to[*next as usize] = number;
        *next += 1;
    };
    for at in 0..len {
        for (part, next) in parts.iter().zip(&mut next) {
            put(next, part[at]);
        }
    }
    rest.iter().for_each(|&number| put(&mut next[PLACES - 1], number));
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
            self.buffer.extend(now)?;
            bytes = later;
            self.flush()?;
        }
        Ok(self.buffer.extend(bytes)?)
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
        let directories = &mut tables.directories;
        writer.section(Section::Directory, PAGE, |push| {
            let mut before = 0;
            for directory in &mut *directories {
                for group in directory.groups.chunks_exact_mut(GROUP_LEN) {
                    let long = before + le32(&group[8..]);
                    group[8..12].copy_from_slice(&long.to_le_bytes());
                }
                push(&directory.groups)?;
                before += directory.long.len() as u32;
            }
            Ok(())
        })?;
        writer.section(Section::Long, 8, |push| {
            let mut long = directories.iter().flat_map(|directory| &directory.long);
            long.try_for_each(|row| push(&row.encode()?))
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
        writer
            .section(Section::Units, 8, |push| tables.units.map_or(Ok(()), |units| units(push)))?;
        writer.flush()?;
        let sums = self.sums_from(0);
        let sums_page = writer.start / PAGE_U64;
        writer.section(Section::PageSums, PAGE, |push| {
            sums.chunks(1 << 16).try_for_each(|sums| push(&to_bytes(sums)))
        })?;
        writer.flush()?;
        let sum_sums = to_bytes(&self.sums_from(sums_page));
        writer.section(Section::SumSums, PAGE, |push| push(&sum_sums))?;
        writer.flush()?;
        let mut header = Header {
            files,
            columns: tables.columns,
            tiles: tables.tile_files.len() as u32,
            row_bits: tables.row_bits,
            entries: tables.directories.iter().map(|directory| directory.entries).sum(),
            chunked: tables.units.is_some(),
            sections: writer.sections,
            source: tables.source,
            digest: [0; 32],
        };
        let mut page = Buffer::default();
        page.extend(&header.encode(&sum_sums))?;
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
            buffer.resize(len as usize)?;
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

/// The words as the segment holds them, little-endian.
fn to_bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

/// The start of a units section: how the files were cut, the number of
/// units, and the bytes of all files and of the distinct chunks.
pub(crate) fn unit_header(chunking: Chunking, units: u32, bytes: [u64; 2]) -> Vec<u8> {
    let words = chunking.words().map(u32::to_le_bytes);
    let longs = [u64::from(units), bytes[0], bytes[1]].map(u64::to_le_bytes);
    [words.concat(), longs.concat()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_buffer_that_does_not_fit_in_memory_is_an_error() {
        assert!(Buffer::default().resize(1 << 60).is_err());
    }

    #[test]
    fn numbers_get_in_order_and_none_is_lost() {
        const ID_BITS: u32 = 12;
        let mut sorter = Sorter::default();
        let mut state = 1u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            u64::from((state >> 8) % below)
        };
        for value_len in [1, 2] {
            for len in [0, 1, 2, 3, 5, 63, 499, 500, 501, 503, 4000] {
                // Some ids are lower than those before them.
                for cut in [0, 1, 7, 100] {
                    let numbers: Vec<u64> = (0..len)
                        .map(|nth| {
                            let id = if random(100) < cut { random(4096) } else { nth };
                            let values = [2, 1 << (8 * value_len)][nth as usize % 2];
                            random(values) << ID_BITS | id
                        })
                        .flat_map(|number| [number; 2].into_iter().take(1 + number as usize % 2))
                        .collect();
                    let mut expected = numbers.clone();
                    expected.sort_unstable();
                    expected.dedup();
                    sorter.numbers = numbers;
                    assert_eq!(sorter.sort(value_len, ID_BITS), expected);
                }
            }
        }
    }
}
