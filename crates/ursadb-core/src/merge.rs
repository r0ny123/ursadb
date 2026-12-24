//! Merges segments: the pieces of a build, or what a compaction is given.
//!
//! Partition by partition, the entries of all inputs are read and counted,
//! then put where their rows go. Rows sorted by suffix are the exception: their lists
//! are taken straight from the inputs, one suffix at a time.

use crate::layout::*;
use crate::output::{entry_len, for_entry_len, in_parallel, put_entry, unit_header, writers};
use crate::output::{Buffer, Entries, Output, Push, RowWriter, Tables, TileWriter};
use crate::reader::{list_in, Row, Touched};
use crate::workdir::WorkDir;
use crate::{Error, FileEntry, Result, Segment};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// About how many bytes of the inputs' rows a thread has in memory at once.
const READ: u64 = 16 << 20;

/// An input of a merge.
pub(crate) struct Part<'a> {
    pub segment: &'a Segment,
    /// The number its files get.
    pub files: Vec<u32>,
}

/// Merges `inputs` into one segment at `segment`: their files keep their
/// catalog ids and follow each other in the order given.
///
/// Like a build, it works in a directory of its own inside `scratch`. If it
/// is interrupted, calling it again starts over, or does nothing if the
/// segment was already in place.
pub fn compact(segment: &Path, scratch: &Path, inputs: &[Segment], workers: usize) -> Result<()> {
    if workers == 0 || inputs.is_empty() {
        return Err(Error::Invalid("a compaction needs a worker and a segment"));
    }
    let chunkings: Vec<_> = inputs.iter().map(|input| input.units().map(|u| u.chunking)).collect();
    if chunkings.windows(2).any(|pair| pair[0] != pair[1]) {
        return Err(Error::Invalid("segments are not all chunked in the same way"));
    }
    let mut source = Sha256::new_with_prefix("compact");
    let (mut parts, mut owners) = (Vec::new(), Vec::new());
    for (nth, input) in inputs.iter().enumerate() {
        source.update(input.digest());
        let first = owners.len();
        owners.extend((0..input.file_count()).map(|file| (nth, file)));
        if u32::try_from(owners.len()).is_err() {
            return Err(Error::Invalid("too many files for one segment"));
        }
        parts.push(Part { segment: input, files: (first as u32..owners.len() as u32).collect() });
    }
    let source = source.finalize().into();
    let Some(dir) = WorkDir::open("compact", segment, scratch, source)? else {
        return Ok(());
    };
    let result = dir.path("segment");
    let file = |file: u32| {
        let (input, file) = owners[file as usize];
        inputs[input].file(file)
    };
    if let Err(error) = merge(&result, source, &parts, owners.len() as u32, &file, workers) {
        dir.remove()?;
        return Err(error);
    }
    dir.publish(&result)
}

/// What a merge has in hand.
struct Merge<'a> {
    parts: &'a [Part<'a>],
    /// Each part's file. Threads share them: a process may only have so many
    /// open.
    files: Vec<File>,
    /// In a chunked segment, the first of each part's units in the result.
    first_units: Option<Vec<u32>>,
    columns: u32,
    row_bits: u32,
    /// How many of the numbers from 0 to 2^24 that rows stand for are taken
    /// together at least: whole groups of every segment.
    step: usize,
}

/// What a thread of a merge works with.
struct Work<'a> {
    /// The rows that are being merged, one part's behind the other's.
    loaded: Buffer,
    placed: Buffer,
    rows: RowWriter<'a>,
}

/// Writes the merged segment to `path`. `file` tells what to say of each of
/// its `files`.
pub(crate) fn merge(
    path: &Path,
    source: [u8; 32],
    parts: &[Part],
    files: u32,
    file: &dyn Fn(u32) -> Result<FileEntry>,
    workers: usize,
) -> Result<()> {
    let sum = |of: fn(&Segment) -> u64| parts.iter().map(|part| of(part.segment)).sum::<u64>();
    let chunked = parts.iter().any(|part| part.segment.units().is_some());
    let columns = if chunked { sum(|part| part.header.columns.into()) } else { files.into() };
    let columns = u32::try_from(columns).map_err(|_| Error::Invalid("too many units"))?;
    let tiles = u32::try_from(sum(|part| part.header.tiles.into()));
    let tiles = tiles.map_err(|_| Error::Invalid("too many tiles"))?;
    let row_bits = || parts.iter().map(|part| part.segment.header.row_bits);
    let (smallest, largest) = (row_bits().min(), row_bits().max());
    let first_units = parts
        .iter()
        .scan(0, |next, part| Some(std::mem::replace(next, *next + part.segment.header.columns)));
    let merge = Merge {
        parts,
        files: parts.iter().map(|part| part.segment.file_to_load()).collect::<Result<_>>()?,
        first_units: chunked.then(|| first_units.collect()),
        columns,
        row_bits: row_bits_for(sum(|part| part.header.entries)).max(largest.unwrap_or(0)),
        step: GROUP_ROWS << (LARGE_ROW_BITS - smallest.unwrap_or(LARGE_ROW_BITS)),
    };
    let output = Output::create(path)?;
    let tiles = TileWriter::new(&output, tiles);
    let mut tile_files = Vec::new();
    for part in parts {
        let ids = part.segment.tile_files(&mut Touched::default())?;
        for id in ids.chunks_exact(4) {
            tile_files.push(mapped(&part.files, le32(id))?);
        }
    }
    let rows = sum(|part| part.header.section(Section::Rows).len);
    let batch = (READ * PARTITIONS as u64 / rows.max(1)).clamp(1, 64) as usize;
    let next = AtomicUsize::new(0);
    let directories = in_parallel(0..writers(workers), |thread| {
        if thread % 2 == 0 {
            tiles.run(|first, rows| merge.tiles(first, rows))?;
        }
        let mut work = Work {
            loaded: Buffer::default(),
            placed: Buffer::default(),
            rows: RowWriter::new(&output, columns, merge.row_bits, true),
        };
        loop {
            let first = next.fetch_add(batch, Ordering::Relaxed);
            if first >= PARTITIONS {
                return work.rows.finish();
            }
            let numbers = first * PARTITION_ROWS..PARTITIONS.min(first + batch) * PARTITION_ROWS;
            merge.batch(numbers.clone(), &mut work)?;
            parts.iter().try_for_each(|part| part.segment.release_directory(&numbers))?;
        }
    })?;
    let units = |push: &mut Push| merge.units(push);
    output.finish(Tables {
        source,
        files,
        columns,
        row_bits: merge.row_bits,
        tiles: tiles.extent,
        tile_files: &tile_files,
        directories: directories.into_iter().flatten().collect(),
        file,
        tails: &|top| merge.tails(top),
        units: chunked.then_some(&units),
    })
}

/// The number that the merged segment has for a part's file.
fn mapped(files: &[u32], id: u32) -> Result<u32> {
    match files.get(id as usize) {
        Some(&file) => Ok(file),
        None => Err(Error::Corrupt("file out of range")),
    }
}

fn len(runs: &[Vec<Extent>]) -> u64 {
    runs.iter().flatten().map(|run| run.len).sum()
}

impl Merge<'_> {
    /// Merges the rows for the numbers of some partitions, having asked for
    /// all of them at once.
    fn batch(&self, all: Range<usize>, work: &mut Work) -> Result<()> {
        let runs = self.runs(all.clone())?;
        for (part, runs) in self.parts.iter().zip(&runs) {
            runs.iter().for_each(|run| part.segment.prefetch(run.offset, run.len));
        }
        if len(&runs) <= READ {
            return self.load(all, &runs, work);
        }
        let (mut from, mut bytes) = (all.start, 0);
        for at in all.clone().step_by(self.step) {
            let more = len(&self.runs(at..at + self.step)?);
            if at > from && bytes + more > READ {
                self.load(from..at, &self.runs(from..at)?, work)?;
                (from, bytes) = (at, 0);
            }
            bytes += more;
        }
        self.load(from..all.end, &self.runs(from..all.end)?, work)
    }

    /// Where each part has the rows for some numbers.
    fn runs(&self, numbers: Range<usize>) -> Result<Vec<Vec<Extent>>> {
        self.parts.iter().map(|part| part.segment.runs(numbers.clone())).collect()
    }

    /// Merges the rows for some numbers, which fit in memory.
    fn load(&self, numbers: Range<usize>, runs: &[Vec<Extent>], work: &mut Work) -> Result<()> {
        work.loaded.resize(0);
        let mut next = Vec::with_capacity(self.parts.len());
        for ((part, runs), file) in self.parts.iter().zip(runs).zip(&self.files) {
            next.push(work.loaded.len());
            part.segment.load(file, runs, &mut work.loaded)?;
        }
        // Entries are read eight bytes at a time.
        work.loaded.extend(&[0; 8]);
        let mut from = numbers.start;
        while from < numbers.end {
            let to = numbers.end.min((from / PARTITION_ROWS + 1) * PARTITION_ROWS);
            self.rows(from..to, &mut next, work)?;
            from = to;
        }
        Ok(())
    }

    /// Merges the rows for numbers of one partition. `next` is where each
    /// part's next row is in memory.
    fn rows(&self, numbers: Range<usize>, next: &mut [usize], work: &mut Work) -> Result<()> {
        let partition = numbers.start / PARTITION_ROWS;
        let first = partition * PARTITION_ROWS;
        // Per row, how many entries it has, and how many of them are not in
        // lists by suffix.
        let (mut counts, mut plain) = ([0u64; PARTITION_ROWS], [0u32; PARTITION_ROWS]);
        // The rows with such lists: number, part and bytes.
        let mut sorted = Vec::new();
        let mut unsorted = Vec::with_capacity(self.parts.len());
        let data = &*work.loaded.bytes();
        for (at, next) in next.iter_mut().enumerate() {
            let segment = self.parts[at].segment;
            let mut part = PartRows::new(&segment.header, data);
            for group in segment.groups(numbers.clone()) {
                let (number, group) = group?;
                let low = number - first;
                if group.records.is_empty() {
                    // The most common case by far, worth to be done faster.
                    *next = part.add_short(low, group.counts, *next, &mut plain);
                    continue;
                }
                let step = if part.small { GROUP_ROWS } else { 1 };
                group.each(|nth, row| {
                    let (low, bytes) = (low + nth * step, *next..*next + row.len as usize);
                    *next = bytes.end;
                    if row.by_suffix {
                        sorted.push((low, at, &data[bytes]));
                        // Its entries are only asked for if the row is sorted
                        // again, however few are left of those it had.
                        counts[low] += u64::from(row.count.max(BY_SUFFIX_ENTRIES));
                    } else {
                        part.add(low, &row, bytes.start, &mut plain);
                    }
                    Ok(())
                })?;
            }
            unsorted.push(part);
        }
        sorted.sort_unstable_by_key(|&(low, part, _)| (low, part));
        let (mut next, mut starts) = ([0u32; PARTITION_ROWS], [0; PARTITION_ROWS + 1]);
        for low in 0..PARTITION_ROWS {
            counts[low] += u64::from(plain[low]);
            next[low] = starts[low] as u32;
            starts[low + 1] = starts[low] + plain[low] as usize;
        }
        work.placed.resize(starts[PARTITION_ROWS] * entry_len(self.row_bits, self.columns));
        let placed = work.placed.bytes();
        for (nth, part) in unsorted.iter().enumerate() {
            let map = self.column(nth);
            for_entry_len!(self.row_bits, self.columns, place(part, map, &mut next, placed))?;
        }
        let entries = Entries { counts: &counts, starts: &starts, bytes: placed };
        let range = numbers.start - first..numbers.end - first;
        work.rows.partition(partition, range, entries, |low, suffix, columns| {
            let from = sorted.partition_point(|row| row.0 < low);
            for &(_, part, row) in sorted[from..].iter().take_while(|row| row.0 == low) {
                let map = self.column(part);
                let list = list_in(row, suffix)?;
                read_list(list, self.parts[part].segment.header.columns, |column| {
                    columns.push(map(column)?);
                    Ok(())
                })?;
            }
            Ok(())
        })
    }

    /// The column that a column of a part becomes.
    fn column(&self, part: usize) -> impl Fn(u32) -> Result<u32> + '_ {
        let files = &self.parts[part].files;
        let count = self.parts[part].segment.header.columns;
        let first = self.first_units.as_ref().map(|first| first[part]);
        move |column| match first {
            Some(first) if column < count => Ok(first + column),
            Some(_) => Err(Error::Corrupt("unit out of range")),
            None => mapped(files, column),
        }
    }

    /// Joins the rows of all parts' tiles from `first` on: each part's bits
    /// behind those of the parts before it.
    fn tiles(&self, first: usize, rows: &mut [u8]) -> Result<()> {
        let tiles = |part: &Part| part.segment.header.tiles;
        let width = tile_row_len(self.parts.iter().map(tiles).sum());
        let count = rows.len() / width;
        let mut start = 0;
        for part in self.parts.iter().filter(|part| tiles(part) > 0) {
            let len = tile_row_len(tiles(part));
            let (at, bytes) = ((first * len) as u64, (count * len) as u64);
            let theirs =
                part.segment.section(Section::Tiles, at, bytes, &mut Touched::default())?;
            let (byte, shift) = (start as usize / 8, start % 8);
            let used = tiles(part).div_ceil(8) as usize;
            for (row, theirs) in rows.chunks_exact_mut(width).zip(theirs.chunks_exact(len)) {
                // Seven bytes at a time leave room to shift them.
                for (nth, bits) in theirs[..used].chunks(7).enumerate() {
                    let mut word = [0; 8];
                    word[..bits.len()].copy_from_slice(bits);
                    let word = (u64::from_le_bytes(word) << shift).to_le_bytes();
                    let to = row[byte + 7 * nth..].iter_mut();
                    to.zip(word).for_each(|(to, bits)| *to |= bits);
                }
            }
            part.segment.release(part.segment.header.section(Section::Tiles).offset + at, bytes);
            start += tiles(part);
        }
        Ok(())
    }

    fn tails(&self, top: u32) -> Result<Vec<u64>> {
        let mut tails = Vec::new();
        for (nth, part) in self.parts.iter().enumerate() {
            let map = self.column(nth);
            let rows = top << 16..(top + 1) << 16;
            for tail in part.segment.tails(rows, &mut Touched::default())?.chunks_exact(8) {
                tails.push(u64::from(le32(tail)) << 32 | u64::from(map(le32(&tail[4..]))?));
            }
        }
        tails.sort_unstable();
        tails.dedup();
        Ok(tails)
    }

    /// Writes the units of all parts, one part's behind the other's.
    fn units(&self, push: &mut Push) -> Result<()> {
        let units = || self.parts.iter().filter_map(|part| Some((part, part.segment.units()?)));
        let sum = |of: fn(&crate::Units) -> u64| units().map(|(_, units)| of(&units)).sum::<u64>();
        let bytes = [sum(|units| units.input_bytes), sum(|units| units.unique_bytes)];
        let (_, some) = units().next().expect("a chunked merge has units");
        push(&unit_header(some.chunking, self.columns, bytes))?;
        let mut touched = Touched::default();
        let mut start = 0u64;
        for (part, units) in units() {
            for unit in 0..units.count {
                push(&start.to_le_bytes())?;
                start += part.segment.unit_files(unit, &mut touched)?.len() as u64 / 4;
            }
        }
        push(&start.to_le_bytes())?;
        for (part, units) in units() {
            for unit in 0..units.count {
                for file in part.segment.unit_files(unit, &mut touched)?.chunks_exact(4) {
                    push(&mapped(&part.files, le32(file))?.to_le_bytes())?;
                }
            }
        }
        Ok(())
    }
}

/// How many entries each number of a partition has.
type Counts = [u32; PARTITION_ROWS];

/// So many entries are written at once.
const FEW: usize = 8;

/// The entries of a part that are not in lists by suffix, for numbers of one
/// partition.
struct PartRows<'a> {
    /// Also has eight bytes after the last entry.
    data: &'a [u8],
    entry_len: usize,
    /// Whether a row stands for 64 numbers.
    small: bool,
    /// The low 12 bits of the number of each entry, and some more to spare.
    lows: Vec<u16>,
    entries: usize,
    /// Where entries that follow each other start in `data` and in `lows`.
    stretches: Vec<(usize, usize)>,
    /// Where the last of these ends in `data`.
    end: usize,
}

impl<'a> PartRows<'a> {
    fn new(header: &Header, data: &'a [u8]) -> Self {
        let entry_len = entry_len(header.row_bits, header.columns);
        let small = header.row_bits == SMALL_ROW_BITS;
        let (lows, stretches) = (Vec::new(), Vec::new());
        Self { data, entry_len, small, lows, entries: 0, stretches, end: usize::MAX }
    }

    /// Makes room for some entries of rows that start at `start` of the data.
    fn grow(&mut self, entries: usize, start: usize) {
        if self.end != start {
            self.stretches.push((start, self.entries));
        }
        self.end = start + entries * self.entry_len;
        let len = self.entries + entries + FEW;
        if self.lows.len() < len {
            self.lows.resize(2 * len, 0);
        }
    }

    /// Adds a row, and its entries to the number of those each number has.
    fn add(&mut self, low: usize, row: &Row, start: usize, counts: &mut Counts) {
        let count = row.count as usize;
        self.grow(count, start);
        self.lows[self.entries..][..count].fill(low as u16);
        self.entries += count;
        if self.small {
            self.tell_apart(count, counts);
        } else {
            counts[low] += row.count;
        }
    }

    /// Does the same for the rows of a group without long ones. Returns
    /// where they end.
    fn add_short(&mut self, low: usize, rows: &[u8], start: usize, counts: &mut Counts) -> usize {
        let all = rows.iter().map(|&count| usize::from(count)).sum();
        self.grow(all, start);
        let step = if self.small { GROUP_ROWS } else { 1 };
        for (nth, &count) in rows.iter().enumerate() {
            let (low, count) = ((low + nth * step) as u16, usize::from(count));
            // Most rows are so short that this is all, and it is done in any
            // case, which spares the processor a guess.
            let lows = &mut self.lows[self.entries..][..count.max(FEW)];
            let (few, more) = lows.split_at_mut(FEW);
            few.fill(low);
            more.fill(low);
            self.entries += count;
            if !self.small {
                counts[usize::from(low) % PARTITION_ROWS] += count as u32;
            }
        }
        if self.small {
            self.tell_apart(all, counts);
        }
        self.end
    }

    /// Counts the last entries of a small part, having looked up in each
    /// which of the numbers of its row it belongs to.
    fn tell_apart(&mut self, entries: usize, counts: &mut Counts) {
        let start = self.end - entries * self.entry_len;
        let bytes = self.data[start + 1..].iter().step_by(self.entry_len);
        for (low, byte) in self.lows[self.entries - entries..self.entries].iter_mut().zip(bytes) {
            *low |= u16::from(byte & 63);
            counts[usize::from(*low) % PARTITION_ROWS] += 1;
        }
    }
}

/// Puts a part's entries where their rows go.
fn place<const SMALL: bool, const LEN: usize>(
    part: &PartRows,
    map: impl Fn(u32) -> Result<u32>,
    next: &mut [u32; PARTITION_ROWS],
    out: &mut [u8],
) -> Result<()> {
    let id_at = if part.small { 16 } else { 8 };
    let id_mask = (1 << (8 * part.entry_len - id_at)) - 1;
    let ends = part.stretches.iter().skip(1).map(|stretch| stretch.1).chain([part.entries]);
    for (&(mut at, first), end) in part.stretches.iter().zip(ends) {
        for &low in &part.lows[first..end] {
            let low = low as usize % PARTITION_ROWS;
            let entry = le64(&part.data[at..]);
            let column = map((entry >> id_at & id_mask) as u32)?;
            put_entry::<SMALL, LEN>(out, next[low] as usize, low, entry as u8, column);
            next[low] += 1;
            at += part.entry_len;
        }
    }
    Ok(())
}
