//! Merges segments: the pieces of a build, or what a compaction is given.
//!
//! A row has the same number in all of them. So the inputs are read and the
//! result is written row by row from the first to the last: the entries of
//! one input behind those of the other, or if that makes a long row, sorted.

use crate::layout::*;
use crate::output::{in_parallel, put_entry, unit_header, writers};
use crate::output::{Buffer, Output, Push, RowWriter, Sorter, Tables, TileWriter};
use crate::reader::{Group, Touched};
use crate::workdir::WorkDir;
use crate::{Error, FileEntry, Result, Segment};
use sha2::{Digest, Sha256};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

const LONG: u8 = LONG_ENTRIES as u8;

/// About how many bytes of the inputs' rows a thread has in memory at once.
const READ: u64 = if cfg!(test) { 4 << 10 } else { 16 << 20 };

/// How many numbers of a sorted row are in memory at a time, if its values
/// are spread evenly.
const NUMBERS: u64 = if cfg!(test) { 100 } else { 1 << 20 };

/// An input of a merge.
pub(crate) struct Part<'a> {
    pub segment: &'a Segment,
    /// The ids its files get.
    pub files: Ids<'a>,
}

/// The ids that those of a part, from 0 on, become.
#[derive(Clone)]
pub(crate) enum Ids<'a> {
    /// These, one after another.
    Range(Range<u32>),
    Each(&'a [u32]),
}

impl Ids<'_> {
    #[inline(always)]
    fn of(&self, id: u32) -> Option<u32> {
        match self {
            Self::Range(range) => (id < range.end - range.start).then(|| range.start + id),
            Self::Each(ids) => ids.get(id as usize).copied(),
        }
    }
}

const BAD_ID: Error = Error::Corrupt("id out of range");

/// Merges `inputs` into one segment at `segment`: their files keep their
/// catalog ids and get new ones in the segment, which follow no order.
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
    // Small segments are merged behind the others. Their files' ids are also
    // higher then, so that those in a row go up.
    let mut inputs: Vec<_> = inputs.iter().collect();
    inputs.sort_by_key(|input| std::cmp::Reverse(input.header.row_bits));
    let mut source = Sha256::new_with_prefix("compact");
    let (mut parts, mut owners) = (Vec::new(), Vec::new());
    for (nth, input) in inputs.iter().enumerate() {
        source.update(input.digest());
        let first = owners.len() as u32;
        owners.extend((0..input.file_count()).map(|file| (nth, file)));
        let Ok(end) = u32::try_from(owners.len()) else {
            return Err(Error::Invalid("too many files for one segment"));
        };
        parts.push(Part { segment: input, files: Ids::Range(first..end) });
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
    /// How to read each part's entries, and those that are new already.
    old: Vec<Entries<'a>>,
    new: Entries<'a>,
    row_bits: u32,
    /// How many of the numbers from 0 to 2^24 that rows stand for are taken
    /// together at least: whole groups of every segment.
    step: usize,
}

/// What a thread of a merge works with.
struct Work<'a> {
    /// The rows that are being merged, one part's behind the other's.
    loaded: Buffer,
    /// Per part, which stretches of its file are where in `loaded`.
    places: Vec<Vec<(Extent, usize)>>,
    /// If the merged segment is a large one, which parts are small, and the
    /// group each has for the partition: a row of it stands for a group here.
    small: Vec<(usize, Group)>,
    rows: RowWriter<'a>,
    /// The entries that small segments have for a group, with their new ids,
    /// and those of its long rows, as their numbers.
    found: Vec<u64>,
    split: Vec<u64>,
    sorter: Sorter,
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
    let sum = |of: fn(&Segment) -> u64| {
        parts.iter().map(|part| of(part.segment)).fold(0, u64::saturating_add)
    };
    let chunked = parts.iter().any(|part| part.segment.units().is_some());
    let columns = if chunked { sum(|part| part.header.columns.into()) } else { files.into() };
    let columns = u32::try_from(columns).map_err(|_| Error::Invalid("too many units"))?;
    let tiles = u32::try_from(sum(|part| part.header.tiles.into()));
    let tiles = tiles.map_err(|_| Error::Invalid("too many tiles"))?;
    let row_bits = || parts.iter().map(|part| part.segment.header.row_bits);
    let (smallest, largest) = (row_bits().min(), row_bits().max());
    let mut units = 0u32;
    let old = parts.iter().map(|part| {
        let columns = part.segment.header.columns;
        // Fits, as the sum does.
        units = units.wrapping_add(columns);
        let ids = if chunked { Ids::Range(units - columns..units) } else { part.files.clone() };
        Entries::new(columns, ids)
    });
    let merge = Merge {
        parts,
        old: old.collect(),
        new: Entries::new(columns, Ids::Range(0..columns)),
        row_bits: row_bits_for(sum(|part| part.header.entries)).max(largest.unwrap_or(0)),
        step: GROUP_ROWS << (LARGE_ROW_BITS - smallest.unwrap_or(LARGE_ROW_BITS)),
    };
    let output = Output::create(path)?;
    let tiles = TileWriter::new(&output, tiles);
    let mut tile_files = Vec::new();
    for part in parts {
        let ids = part.segment.tile_files(&mut Touched::default())?;
        for id in ids.chunks_exact(4) {
            tile_files.push(part.files.of(le32(id)).ok_or(BAD_ID)?);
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
            places: Vec::new(),
            small: Vec::new(),
            rows: RowWriter::new(&output),
            found: Vec::new(),
            split: Vec::new(),
            sorter: Sorter::default(),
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
        units: chunked.then_some(&units),
    })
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
        work.loaded.resize(0)?;
        work.places.clear();
        for (part, runs) in self.parts.iter().zip(runs) {
            let mut at = work.loaded.len();
            let place = |run: &Extent| {
                at += run.len as usize;
                (*run, at - run.len as usize)
            };
            work.places.push(runs.iter().map(place).collect());
            part.segment.load(runs, &mut work.loaded)?;
        }
        work.loaded.resize(work.loaded.len() + SPARE)?;
        for first in numbers.step_by(GROUP_ROWS * self.numbers()) {
            self.group(first, work)?;
        }
        Ok(())
    }

    /// How many numbers a row of the merged segment stands for.
    fn numbers(&self) -> usize {
        1 << (LARGE_ROW_BITS - self.row_bits)
    }

    /// Merges the rows of the group whose first number this is.
    fn group(&self, first: usize, work: &mut Work) -> Result<()> {
        let group = first / self.numbers() / GROUP_ROWS;
        let value_lens = value_lens(self.row_bits, group);
        let data = &*work.loaded.bytes();
        let mut parts = Vec::with_capacity(self.parts.len());
        let (partition, starts) = (first / PARTITION_ROWS, first.is_multiple_of(PARTITION_ROWS));
        if starts {
            work.small.clear();
        }
        for (nth, (part, places)) in self.parts.iter().zip(&work.places).enumerate() {
            let place = |offset: u64, len: u64| {
                let after = places.partition_point(|(run, _)| run.offset <= offset);
                match after.checked_sub(1).map(|nth| places[nth]) {
                    Some((run, at)) if offset + len <= run.offset + run.len => {
                        Ok(offset - run.offset + at as u64)
                    }
                    // Of a group without short rows.
                    _ if len == 0 => Ok(0),
                    _ => Err(Error::Corrupt("directory of long rows")),
                }
            };
            if part.segment.header.row_bits == self.row_bits {
                parts.push((&self.old[nth], part.segment.group(group, &value_lens, place)?));
            } else if starts {
                let value_lens = [SMALL_VALUE as u8; GROUP_ROWS];
                work.small.push((nth, part.segment.group(partition, &value_lens, place)?));
            }
        }
        let mut found = 0;
        for (nth, rows) in &mut work.small {
            let old = &self.old[*nth];
            let row = rows.next(first / GROUP_ROWS % GROUP_ROWS, SMALL_VALUE + old.id_width);
            found += old.gather(row, data, &mut work.found, found)?;
        }
        let found = &work.found[..found];
        // A long row makes a long one, however few entries it has.
        let split = count(found);
        let mut counts = split;
        for (_, group) in &parts {
            let add = |(count, &size): (&mut u64, &u8)| *count += u64::from(size.min(LONG));
            counts.iter_mut().zip(&group.sizes).for_each(add);
        }
        if value_lens.iter().zip(&counts).any(|(&value_len, &count)| value_len == 0 && count > 0) {
            return Err(Error::Corrupt("entries in a row without any"));
        }
        let is_long = |nth: usize| counts[nth] >= LONG_ENTRIES;
        let (out, directory) = work.rows.next(partition);
        let (start, mut end, mut numbers) = (out.len(), out.len(), 0);
        out.resize(start + GROUP_ROWS * (usize::from(LONG) * 8) + SPARE)?;
        let bytes = out.bytes();
        let (mut long, mut next) = (Vec::new(), [0; GROUP_ROWS]);
        for nth in 0..GROUP_ROWS {
            let value_len = value_lens[nth].into();
            for (entries, group) in &mut parts {
                let row = group.next(nth, value_len + entries.id_width);
                if is_long(nth) {
                    long.push((*entries, row));
                } else {
                    end = entries.copy(row, value_len, data, &self.new, bytes, end)?;
                }
            }
            // The entries of small segments go behind these.
            let more = split[nth] as usize;
            if is_long(nth) {
                next[nth] = numbers;
                numbers += more;
            } else {
                next[nth] = end;
                end += more * (value_len + self.new.id_width);
            }
        }
        work.split.resize(numbers, 0);
        for &entry in found {
            let (nth, id) = ((entry >> 16) as usize % GROUP_ROWS, entry >> (8 * SMALL_VALUE));
            let value_len = usize::from(value_lens[nth]);
            if is_long(nth) {
                let (value, _) = split_entry(entry, value_len, 0);
                work.split[next[nth]] = value << self.new.id_bits | id;
                next[nth] += 1;
            } else {
                let len = value_len + self.new.id_width;
                let entry = entry & ((1 << (8 * value_len)) - 1) | id << (8 * value_len);
                match self.new.id_width {
                    2 => put_entry::<2>(bytes, next[nth], len, entry),
                    _ => put_entry::<4>(bytes, next[nth], len, entry),
                }
                next[nth] += len;
            }
        }
        out.resize(end)?;
        directory.add_group(start, &counts);
        let mut rows = &long[..];
        for nth in (0..GROUP_ROWS).filter(|&nth| is_long(nth)) {
            let row;
            (row, rows) = rows.split_at(parts.len());
            let value_len = value_lens[nth].into();
            let row = if self.row_bits == SMALL_ROW_BITS {
                self.join(row, value_len, data, out)?
            } else {
                let more = &work.split[next[nth] - split[nth] as usize..next[nth]];
                self.sort(row, more, value_len, data, &mut work.sorter, out)?
            };
            directory.add_long(first % PARTITION_ROWS / self.numbers() + nth, row);
        }
        work.rows.flush(true)
    }

    /// Puts the entries that the parts have for a row one after another.
    fn join(
        &self,
        rows: &[(&Entries, Row)],
        value_len: usize,
        data: &[u8],
        out: &mut Buffer,
    ) -> Result<Row> {
        let start = out.len();
        let count = rows.iter().map(|(_, row)| row.count).sum();
        let len = count * (value_len + self.new.id_width) as u64;
        let mut end = start;
        out.resize(start + len as usize + SPARE)?;
        for (entries, row) in rows {
            end = entries.copy(*row, value_len, data, &self.new, out.bytes(), end)?;
        }
        out.resize(end)?;
        Ok(Row { offset: start as u64, len, count, sorted: false })
    }

    /// Writes the entries that the parts have for a long row in order, and
    /// `more` numbers.
    fn sort(
        &self,
        rows: &[(&Entries, Row)],
        more: &[u64],
        value_len: usize,
        data: &[u8],
        sorter: &mut Sorter,
        out: &mut Buffer,
    ) -> Result<Row> {
        let (start, id_bits) = (out.len(), self.new.id_bits);
        let count = rows.iter().map(|(_, row)| row.count).sum::<u64>() + more.len() as u64;
        let bits = 8 * value_len as u32 + id_bits;
        out.resize(start + SortedRow::room(count as usize, bits))?;
        let mut sorted = SortedRow::new(&mut out.bytes()[start..]);
        // Of a very long one, only some values are in memory at a time.
        let steps = (count / NUMBERS).clamp(1, 256).next_power_of_two();
        let mut left = count as usize;
        for step in 0..steps {
            let first_bytes = 256 / steps * step..256 / steps * (step + 1);
            let numbers = &mut sorter.numbers;
            numbers.clear();
            for (entries, row) in rows {
                entries.numbers(*row, value_len, &first_bytes, data, id_bits, numbers)?;
            }
            match steps {
                1 => numbers.extend_from_slice(more),
                _ => {
                    let wanted = |number: &&u64| first_bytes.contains(&(*number >> (bits - 8)));
                    numbers.extend(more.iter().filter(wanted));
                }
            }
            let numbers = sorter.sort(value_len, id_bits);
            // There is no room for more than the rows say they have.
            left = left.checked_sub(numbers.len()).ok_or(BAD_ROW)?;
            sorted.put(numbers);
        }
        let row = sorted.finish(start);
        out.resize(start + row.len as usize)?;
        Ok(row)
    }

    /// Joins the rows of all parts' tiles from `first` on: each part's bits
    /// behind those of the parts before it.
    fn tiles(&self, first: usize, rows: &mut [u8]) -> Result<()> {
        let width = tile_row_len(self.parts.iter().map(|part| part.segment.header.tiles).sum());
        let count = rows.len() / width;
        let mut parts = Vec::new();
        for segment in self.parts.iter().map(|part| part.segment) {
            let tiles = segment.header.tiles;
            let len = tile_row_len(tiles);
            let at = segment.header.section(Section::Tiles).offset + (first * len) as u64;
            // Eight bytes are read at a time, and some page is always behind.
            let bytes = segment.read(at, (count * len + 8) as u64, &mut Touched::default())?;
            parts.push((bytes, len, tiles));
        }
        for (nth, row) in rows.chunks_exact_mut(width).enumerate() {
            let (mut word, mut filled, mut at) = (0, 0, 0);
            for &(bytes, len, tiles) in &parts {
                for tile in (0..tiles).step_by(64) {
                    let more = (tiles - tile).min(64);
                    let bits = le64(&bytes[nth * len + tile as usize / 8..]);
                    let bits = bits & u64::MAX >> (64 - more);
                    word |= bits << filled;
                    filled += more;
                    if filled >= 64 {
                        row[at..at + 8].copy_from_slice(&word.to_le_bytes());
                        at += 8;
                        filled -= 64;
                        word = bits.checked_shr(more - filled).unwrap_or(0);
                    }
                }
            }
            for (to, bits) in row[at..].iter_mut().zip(word.to_le_bytes()) {
                *to = bits;
            }
        }
        for (segment, (_, len, _)) in self.parts.iter().map(|part| part.segment).zip(parts) {
            let at = segment.header.section(Section::Tiles).offset + (first * len) as u64;
            segment.release(at, (count * len) as u64);
        }
        Ok(())
    }

    /// Writes the units of all parts, one part's behind the other's.
    fn units(&self, push: &mut Push) -> Result<()> {
        let units = || self.parts.iter().filter_map(|part| Some((part, part.segment.units()?)));
        let sum = |of: fn(&crate::Units) -> u64| {
            units().map(|(_, units)| of(&units)).fold(0, u64::saturating_add)
        };
        let bytes = [sum(|units| units.input_bytes), sum(|units| units.unique_bytes)];
        let (_, some) = units().next().expect("a chunked merge has units");
        let count = units().map(|(_, units)| units.count).sum();
        push(&unit_header(some.chunking, count, bytes))?;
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
                    push(&part.files.of(le32(file)).ok_or(BAD_ID)?.to_le_bytes())?;
                }
            }
        }
        Ok(())
    }
}

/// How many of these entries of small segments each row of a group has.
fn count(found: &[u64]) -> [u64; GROUP_ROWS] {
    // Entries of one row are often next to each other, and adding to a number
    // that was only just written takes longer. So there are four of each.
    let mut counts = [[0; GROUP_ROWS]; 4];
    for (turn, entry) in found.iter().enumerate() {
        counts[turn % 4][(entry >> 16) as usize % GROUP_ROWS] += 1;
    }
    std::array::from_fn(|nth| counts.iter().map(|counts| counts[nth]).sum())
}

/// So many bytes may be read and written behind the last entry of a row.
const SPARE: usize = 32;

/// How entries are read, and what becomes of their ids.
struct Entries<'a> {
    ids: Ids<'a>,
    id_width: usize,
    id_bits: u32,
}

impl<'a> Entries<'a> {
    fn new(columns: u32, ids: Ids<'a>) -> Self {
        Self { ids, id_width: id_width(columns), id_bits: id_bits(columns) }
    }

    /// Writes the entries of a row at `to` of `out`, with their new ids, and
    /// tells where they end.
    ///
    /// Two at a time, and at least two: most rows have no more, and which ones
    /// do is what the processor cannot foresee.
    #[inline(always)]
    fn copy(
        &self,
        row: Row,
        value_len: usize,
        data: &[u8],
        new: &Entries,
        out: &mut [u8],
        to: usize,
    ) -> Result<usize> {
        let (len, new_len) = (value_len + self.id_width, value_len + new.id_width);
        let (value_bits, id_mask) = (8 * value_len, (1 << (8 * self.id_width)) - 1);
        let (mut from, mut at, mut left) = (row.offset as usize, to, row.count as i64);
        let mut inside = true;
        loop {
            for nth in 0..2 {
                let entry = le64(&data[from + nth * len..]);
                let id = self.ids.of((entry >> value_bits & id_mask) as u32);
                inside &= id.is_some() | (nth as i64 >= left);
                let id = u64::from(id.unwrap_or(0));
                let entry = entry & ((1 << value_bits) - 1) | id << value_bits;
                out[at + nth * new_len..][..8].copy_from_slice(&entry.to_le_bytes());
            }
            (from, at, left) = (from + 2 * len, at + 2 * new_len, left - 2);
            if left <= 0 {
                break;
            }
        }
        match inside {
            true => Ok(to + row.count as usize * new_len),
            false => Err(BAD_ID),
        }
    }

    /// Puts the entries of a small segment's row at `to` of `found`, each with
    /// its new id above the rest, and tells how many there are.
    ///
    /// Four at a time, and at least four, as in `copy`.
    #[inline(always)]
    fn gather(&self, row: Row, data: &[u8], found: &mut Vec<u64>, to: usize) -> Result<usize> {
        const FOUR: usize = 4;
        let (count, len) = (row.count as usize, SMALL_VALUE + self.id_width);
        let (value_bits, id_mask) = (8 * SMALL_VALUE, (1 << (8 * self.id_width)) - 1);
        if found.len() < to + count + FOUR {
            found.resize(2 * (to + count + FOUR), 0);
        }
        let mut inside = true;
        for nth in (0..count.max(1)).step_by(FOUR) {
            let entries = &data[row.offset as usize + nth * len..][..(FOUR - 1) * len + 8];
            for (turn, found) in found[to + nth..][..FOUR].iter_mut().enumerate() {
                let entry = le64(&entries[turn * len..]);
                let id = self.ids.of((entry >> value_bits & id_mask) as u32);
                inside &= id.is_some() | (nth + turn >= count);
                let id = u64::from(id.unwrap_or(0));
                *found = entry & ((1 << value_bits) - 1) | id << value_bits;
            }
        }
        match inside {
            true => Ok(count),
            false => Err(BAD_ID),
        }
    }

    /// Adds the numbers that a row's entries have if they are sorted, of
    /// those whose first byte is in this range.
    fn numbers(
        &self,
        row: Row,
        value_len: usize,
        first_bytes: &Range<u64>,
        data: &[u8],
        new_id_bits: u32,
        found: &mut Vec<u64>,
    ) -> Result<()> {
        let before = found.len();
        let data = &data[row.offset as usize..];
        let id_bits = if row.sorted { self.id_bits } else { u32::BITS };
        let shift = id_bits + 8 * (value_len as u32 - 1);
        let wanted = first_bytes.start << shift..first_bytes.end << shift;
        if row.sorted {
            let read = |range: Range<u64>| {
                let bytes = data[..row.len as usize].get(range.start as usize..range.end as usize);
                bytes.ok_or(BAD_ROW)
            };
            Numbers::new(row.len, row.count, read)?.find(wanted, |first, mut bits| {
                while bits != 0 {
                    found.push(first + u64::from(bits.trailing_zeros()));
                    bits &= bits - 1;
                }
            })?;
        } else {
            let entries = (0..row.len as usize).step_by(value_len + self.id_width);
            let numbers = entries.map(|at| {
                let (value, id) = split_entry(le64(&data[at..]), value_len, self.id_width);
                value << id_bits | u64::from(id)
            });
            match first_bytes.end - first_bytes.start {
                256 => found.extend(numbers),
                _ => found.extend(numbers.filter(|number| wanted.contains(number))),
            }
        }
        let mut inside = true;
        for number in &mut found[before..] {
            let id = self.ids.of((*number & ((1 << id_bits) - 1)) as u32);
            inside &= id.is_some();
            *number = *number >> id_bits << new_id_bits | u64::from(id.unwrap_or(0));
        }
        match inside {
            true => Ok(()),
            false => Err(BAD_ID),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::*;
    use crate::BuildOptions;

    /// By the limits that tests have, two small segments make a large one, no
    /// load has all rows of a batch, and a long row is sorted in many steps.
    #[test]
    fn a_merge_in_many_steps_loses_nothing() {
        let corpus = Corpus::new(files_of_long_rows(&mut Rng(31)));
        let options = BuildOptions { workers: 1, ..Default::default() };
        let part = |name: &str, files: Range<usize>| {
            let part = build_part(corpus.dir.path(), name, &corpus.inputs[files], &options);
            assert_eq!(part.header.row_bits, SMALL_ROW_BITS);
            part
        };
        let merge = |name: &str, parts: &[Segment]| {
            compact(&corpus.path(name), corpus.dir.path(), parts, 2).unwrap();
            let merged = Segment::open(&corpus.path(name)).unwrap();
            merged.verify().unwrap();
            assert_eq!(merged.header.row_bits, LARGE_ROW_BITS);
            merged
        };
        let some = merge("some", &[part("a", 0..80), part("b", 80..160)]);
        let all = merge("all", &[part("c", 160..256), some]);
        for literal in corpus.files[7].windows(4).chain([&b"F\x01y"[..], b"jjr"]) {
            let query = lit(literal);
            assert_eq!(ids(&[&all], &query), corpus.direct(&query), "{literal:x?}");
        }
    }

    #[test]
    fn a_row_of_more_numbers_than_it_says_is_refused() {
        // Blocks without low bits that stand for 64 numbers, and have 128.
        let mut data = [&[0][..], &[0xff; 16]].concat().repeat(512);
        for head in 1..64u64 {
            data.extend(&(1024 * head).to_le_bytes()[..6]);
            data.extend(&(8 * 17 * head).to_le_bytes()[..6]);
        }
        let row = Row { offset: 0, len: data.len() as u64, count: 64 * 512, sorted: true };
        let entries = |columns| Entries::new(columns, Ids::Range(0..columns));
        let (parts, old, new) = (&[][..], Vec::new(), entries(1 << 16));
        let merge = Merge { parts, old, new, row_bits: LARGE_ROW_BITS, step: GROUP_ROWS };
        let (mut sorter, mut out) = Default::default();
        assert!(merge.sort(&[(&entries(1), row)], &[], 2, &data, &mut sorter, &mut out).is_err());
    }
}
