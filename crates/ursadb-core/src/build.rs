//! Builds a segment from files, in memory that has a limit.
//!
//! Workers read files and deal out their values (`scan.rs`) until the memory
//! is used up; then what is there is written as a piece, a small segment of
//! its own in the build's directory, and they carry on where they were. If all
//! fits, the only piece is the segment. If not, the pieces are merged.
//!
//! A piece appears in the directory only when it is complete. It has the
//! files' places in the input list as their catalog ids, and marks those it
//! has only a part of, so a build that was stopped can tell what is left to
//! do from the pieces it finds.

use crate::input::{named, Form, Input};
use crate::kernels::Kernels;
use crate::layout::*;
use crate::merge::{merge, Ids, Part};
use crate::output::{in_parallel, unit_header, writers};
use crate::output::{Output, Push, RowWriter, Sorter, Tables, TileWriter, WRITE};
use crate::scan::{
    count_entries, fetch, for_each_entry, headroom, Arena, Found, Run, Scan, Tile, Worker, PIECE,
};
use crate::units::Chunking;
use crate::workdir::WorkDir;
use crate::{Error, FileEntry, Result, Segment};
use sha2::{Digest, Sha256};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

#[derive(Clone, Copy)]
pub struct BuildOptions {
    /// Threads; by default one per core, at most 8.
    pub workers: usize,
    /// Bytes of memory to work in.
    pub memory: usize,
    /// Build a chunked segment, whose rows hold the units that files are cut
    /// into this way; see [`crate::units`].
    pub chunking: Option<Chunking>,
    /// How to scan; by default the fastest way this machine has.
    #[doc(hidden)]
    pub kernels: Kernels,
    /// Lay the segment out as one with many entries, however few it has.
    #[doc(hidden)]
    pub large: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        let kernels = Kernels::available()[0];
        Self { workers, memory: 4 << 30, chunking: None, kernels, large: false }
    }
}

/// What a build wrote.
#[derive(Clone, Copy, Debug, Default)]
pub struct BuildStats {
    /// Size of the segment.
    pub segment: u64,
    /// The pieces it was merged from, if it did not fit in memory at once,
    /// and their size.
    pub pieces: usize,
    pub piece_bytes: u64,
}

/// Memory next to the arena: per worker its block, tables and buffers, and
/// once the directory of the rows.
const WORKER_BYTES: usize = 40 << 20;
const SHARED_BYTES: usize = 64 << 20;

/// In a piece, the size of a file that it has only the start or a middle of.
const PARTIAL: u64 = u64::MAX;

/// Builds the segment at `segment` from `inputs`. The ids that files get in
/// the segment follow no order.
///
/// The build works in a directory of its own that it creates inside
/// `scratch`, which must be on the segment's filesystem. If it is
/// interrupted, calling this again with the same path, options and unchanged
/// inputs carries on from what that directory holds, or does nothing if the
/// segment was already in place. Any other segment at the path is
/// refused. The directory is removed at the end; nothing else in `scratch`
/// is touched.
pub fn build(
    segment: &Path,
    scratch: &Path,
    inputs: &[Input],
    options: &BuildOptions,
) -> Result<BuildStats> {
    if options.workers == 0 {
        return Err(Error::Invalid("a build needs a worker"));
    }
    if u32::try_from(inputs.len()).is_err() {
        return Err(Error::Invalid("too many files for one segment"));
    }
    let (source, sizes) = fingerprint(inputs, options.chunking, options.workers)?;
    fs::create_dir_all(scratch)?;
    let Some(dir) = WorkDir::open("build", segment, scratch, source)? else {
        return Ok(BuildStats { segment: fs::metadata(segment)?.len(), ..Default::default() });
    };
    let result = dir.path("segment");
    match make_segment(&dir, &result, source, &sizes, inputs, options) {
        Ok(stats) => dir.publish(&result).map(|()| stats),
        Err(error) => {
            dir.give_up();
            Err(error)
        }
    }
}

/// Writes the segment to `result`, in `dir`, going on from the pieces there.
fn make_segment(
    dir: &WorkDir,
    result: &Path,
    source: [u8; 32],
    sizes: &[u64],
    inputs: &[Input],
    options: &BuildOptions,
) -> Result<BuildStats> {
    let mut pieces = dir.pieces(|before| piece_source(source, before))?;
    let mut done = vec![false; inputs.len()];
    for piece in &pieces {
        for file in 0..piece.file_count() {
            let file = piece.file(file)?;
            let slot = done.get_mut(file.catalog_id as usize);
            *slot.ok_or(Error::Corrupt("piece of another build"))? |= file.size != PARTIAL;
        }
    }
    let mut order: Vec<u32> = (0..inputs.len() as u32).filter(|&at| !done[at as usize]).collect();
    // The largest first, so that no worker is left with one at the end.
    order.sort_by_key(|&at| std::cmp::Reverse(sizes[at as usize]));

    let work = options.workers * WORKER_BYTES + SHARED_BYTES;
    // Each worker takes a piece before it reads anything.
    let limit = options.memory.saturating_sub(work).max(2 * options.workers * PIECE);
    let mut scan = Scan {
        inputs,
        order,
        next: AtomicUsize::new(0),
        arena: Arena::new(limit + options.workers * headroom(options.chunking))?,
        limit,
        // Far more than any but a file made for it puts in one partition, and
        // so little that 31 bits tell every place in what is written of it.
        longest: (limit / PARTITIONS * 32).clamp(16 << 20, 1 << 30) / options.workers / PAGE,
        full: AtomicBool::new(false),
        chunking: options.chunking,
        dictionary: Mutex::default(),
        kernels: options.kernels,
        failed: AtomicBool::new(false),
    };
    let worker = |number| Worker::new(number, options.chunking);
    let mut workers: Vec<_> = (0..options.workers).map(worker).collect();
    // A build that was stopped in its merge has nothing left to read.
    let mut more = pieces.is_empty() || !scan.order.is_empty();
    while more {
        let found = in_parallel(workers.iter_mut(), |worker| worker.round(&scan))?;
        more = scan.next.load(Ordering::Relaxed) < scan.order.len()
            || workers.iter().any(Worker::is_reading);
        let whole = !more && pieces.is_empty();
        if whole {
            // Its buffers are of no more use.
            workers = Vec::new();
        }
        let path = if whole { result.into() } else { dir.path("piece.tmp") };
        write_piece(&path, piece_source(source, &pieces), &scan, found, whole, options)?;
        scan.arena.reset();
        scan.full = AtomicBool::new(false);
        scan.dictionary = Mutex::default();
        if !whole {
            pieces.push(dir.add_piece(&path, pieces.len())?);
        }
    }
    drop((scan, workers));
    if !pieces.is_empty() {
        merge_pieces(result, source, inputs, &pieces, options.workers)?;
    }
    Ok(BuildStats {
        segment: fs::metadata(result)?.len(),
        pieces: pieces.len(),
        piece_bytes: pieces.iter().map(|piece| piece.byte_len() as u64).sum(),
    })
}

/// What the piece that follows these is made from. It names the one before,
/// so that a piece cannot go missing or be another one's.
fn piece_source(source: [u8; 32], pieces: &[Segment]) -> [u8; 32] {
    match pieces.last() {
        Some(last) => Sha256::new_with_prefix(source).chain_update(last.digest()).finalize().into(),
        None => source,
    }
}

/// What the segment is made from, and the size of each file. A pack
/// grows, but the range of one of its samples never changes. The error
/// names every input that is not there, a line for each.
fn fingerprint(
    inputs: &[Input],
    chunking: Option<Chunking>,
    workers: usize,
) -> Result<([u8; 32], Vec<u64>)> {
    let describe = |inputs: &[Input]| {
        let (mut text, mut sizes) = (Vec::new(), Vec::with_capacity(inputs.len()));
        let mut missing = Vec::new();
        for (id, path, form) in inputs {
            let file = fs::metadata(path).and_then(|stat| match stat.is_file() {
                true => Ok(stat),
                false => Err(io::Error::other("not a regular file")),
            });
            let stat = match file {
                Ok(stat) => stat,
                Err(error) => {
                    missing.push(named(path, *form)(error).to_string());
                    continue;
                }
            };
            let changed = [stat.mtime(), stat.mtime_nsec(), stat.ctime(), stat.ctime_nsec()];
            let [m, m_nsec, c, c_nsec] = changed.map(|time| time as u64);
            let whole = |tag| [tag, stat.ino(), stat.len(), stat.dev(), m, m_nsec, c, c_nsec];
            let numbers = match *form {
                Form::Raw => whole(0),
                Form::Zstd => whole(1),
                Form::Pack { offset, len } => [2, offset, len, 0, 0, 0, 0, 0],
            };
            // No path has a zero byte.
            text.extend(path.as_os_str().as_encoded_bytes());
            text.push(0);
            [*id].iter().chain(&numbers).for_each(|number| text.extend(number.to_le_bytes()));
            sizes.push(numbers[2]);
        }
        Ok((text, sizes, missing))
    };
    let share = inputs.len().div_ceil(workers).max(1);
    let shares = in_parallel(inputs.chunks(share), describe)?;
    let missing: Vec<_> = shares.iter().flat_map(|(_, _, missing)| missing).cloned().collect();
    if !missing.is_empty() {
        return Err(io::Error::other(missing.join("\n")).into());
    }
    let mut hasher = Sha256::new_with_prefix(format!("{chunking:?}\n"));
    shares.iter().for_each(|(text, ..)| hasher.update(text));
    let sizes = shares.into_iter().flat_map(|(_, sizes, _)| sizes).collect();
    Ok((hasher.finalize().into(), sizes))
}

/// Writes what a round found as a segment. If it is `whole`, that is the
/// segment asked for; otherwise the files go by their place in the inputs.
fn write_piece(
    path: &Path,
    source: [u8; 32],
    scan: &Scan,
    found: Vec<Found>,
    whole: bool,
    options: &BuildOptions,
) -> Result<()> {
    // The files and columns of a worker follow those of the one before it.
    let files: Vec<_> = found.iter().flat_map(|found| found.files.iter().copied()).collect();
    let first_files = starts(found.iter().map(|found| found.files.len() as u32));
    let first_columns = starts(found.iter().map(|found| found.columns));
    let columns = found.iter().map(|found| found.columns).sum();
    let mut tiles = Vec::new();
    for (found, first) in found.iter().zip(&first_files) {
        tiles.extend(found.tiles.iter().map(|tile| (first + tile.file, tile)));
    }
    let output = Output::create(path)?;
    let tile_files: Vec<_> = tiles.iter().map(|tile| tile.0).collect();
    let tile_writer = TileWriter::new(&output, tiles.len() as u32);
    let runs = found.iter().flat_map(|found| found.runs.iter().flatten());
    let words = runs.map(|run| run.len() as u64).sum();
    let row_bits = if options.large { LARGE_ROW_BITS } else { row_bits_for(words) };
    let next = AtomicUsize::new(0);
    // Partitions that follow each other in the file are faster to merge.
    let batch = ((WRITE / 2 * PARTITIONS) as u64 / (4 * words).max(1)).clamp(1, 32) as usize;
    let directories = in_parallel(0..writers(options.workers), |thread| {
        // Half of the threads start with the tiles, so that some work while
        // others wait for the disk.
        if thread % 2 == 0 {
            tile_writer.run(|first, rows| fill_tile_rows(&tiles, options.kernels, first, rows))?;
        }
        let mut writer = PieceWriter {
            rows: RowWriter::new(&output),
            found: &found,
            first_columns: &first_columns,
            columns,
            row_bits,
            sorter: Sorter::default(),
        };
        loop {
            let first = next.fetch_add(batch, Ordering::Relaxed);
            if first >= PARTITIONS {
                return writer.rows.finish();
            }
            for partition in first..PARTITIONS.min(first + batch) {
                writer.partition(partition)?;
            }
        }
    })?;
    let units = scan.chunking.map(|chunking| {
        let bytes = files.iter().filter_map(|file| file.1).sum();
        let chunk_bytes = scan.dictionary.lock().unwrap().chunk_bytes;
        let mut members = Vec::new();
        for (found, first_file) in found.iter().zip(&first_files) {
            members.extend(found.members.iter().map(|&(unit, file)| {
                let unit = first_columns[(unit >> 32) as usize] + unit as u32;
                u64::from(unit) << 32 | u64::from(first_file + file)
            }));
        }
        members.sort_unstable();
        members.dedup();
        let header = unit_header(chunking, columns, [bytes, chunk_bytes]);
        move |push: &mut Push| write_members(&header, &members, push)
    });
    output.finish(Tables {
        source,
        files: files.len() as u32,
        columns,
        row_bits,
        tiles: tile_writer.extent,
        tile_files: &tile_files,
        directories: directories.into_iter().flatten().collect(),
        file: &|file| {
            let (input, size) = files[file as usize];
            let place = u64::from(input);
            let catalog_id = if whole { scan.inputs[input as usize].0 } else { place };
            Ok(FileEntry { catalog_id, size: size.unwrap_or(PARTIAL) })
        },
        units: units.as_ref().map(|units| units as _),
    })
}

/// Writes where each unit's files start and then the files, from pairs of
/// a unit above and a file below, in order.
fn write_members(header: &[u8], members: &[u64], push: &mut Push) -> Result<()> {
    push(header)?;
    // Every unit has a file, so each one's first member marks its start.
    for (at, member) in members.iter().enumerate() {
        if at == 0 || members[at - 1] >> 32 != member >> 32 {
            push(&(at as u64).to_le_bytes())?;
        }
    }
    push(&(members.len() as u64).to_le_bytes())?;
    members.iter().try_for_each(|&member| push(&(member as u32).to_le_bytes()))
}

/// Where the numbers of each worker start if those of all follow each other.
fn starts(counts: impl Iterator<Item = u32>) -> Vec<u32> {
    counts.scan(0, |next, count| Some(std::mem::replace(next, *next + count))).collect()
}

/// Rows of this many entries and more are written sorted. A merge does that
/// with all long ones, but here it takes time that others may wait for.
const SORTED_ENTRIES: u64 = 2048;

/// Writes the rows of a piece.
struct PieceWriter<'a> {
    rows: RowWriter<'a>,
    found: &'a [Found<'a>],
    first_columns: &'a [u32],
    columns: u32,
    row_bits: u32,
    sorter: Sorter,
}

/// Where the entries of a partition go, by the low 12 bits of their numbers.
struct Places {
    counts: [u32; PARTITION_ROWS],
    /// The place of the next entry, and the length of each.
    next: [u32; PARTITION_ROWS],
    lens: [u8; PARTITION_ROWS],
    /// How many numbers a row stands for.
    step: usize,
    id_width: usize,
    end: usize,
}

impl Places {
    fn count(&self, row: usize) -> u64 {
        let counts = &self.counts[row * self.step..(row + 1) * self.step];
        counts.iter().map(|&count| u64::from(count)).sum()
    }

    /// Gives a row the next place.
    fn add(&mut self, row: usize, value_len: u8, place: &mut Row) {
        place.offset = self.end as u64;
        let len = value_len + self.id_width as u8;
        for number in row * self.step..(row + 1) * self.step {
            (self.next[number], self.lens[number]) = (self.end as u32, len);
            self.end += self.counts[number] as usize * usize::from(len);
        }
        place.len = self.end as u64 - place.offset;
    }

    /// Puts the entries that a worker found in their places.
    // On its own the compiler keeps what the loop needs in registers.
    #[inline(never)]
    fn fill<const ID_WIDTH: usize>(&mut self, runs: &[Run], first_column: u32, out: &mut [u8]) {
        assert!(self.id_width == ID_WIDTH && self.end <= out.len());
        let (next, lens, small, room, out) =
            (&mut self.next, &self.lens, self.step > 1, self.end, out.as_mut_ptr());
        let put = |column: u32, key: u32, soon: u32| {
            fetch(out.wrapping_add(next[(soon >> 20) as usize] as usize));
            let number = (key >> 20) as usize;
            let at = next[number] as usize;
            let end = at + usize::from(lens[number]);
            next[number] = end as u32;
            let id = (first_column + column).to_le_bytes();
            debug_assert!(at + 2.max(ID_WIDTH) <= end && end <= room);
            // SAFETY: `add` has set aside room for all the entries, as they
            // were counted in the same runs, each with a value of a byte at
            // least before its id. That goes over the second byte if there is
            // no such. Checking it here takes 3 % of the time of a build.
            unsafe {
                out.add(at).cast::<[u8; 2]>().write(((key >> 4) as u16).to_le_bytes());
                if small {
                    out.add(at + 2).write(number as u8 % 64);
                }
                out.add(end - ID_WIDTH).copy_from_nonoverlapping(id.as_ptr(), ID_WIDTH);
            }
        };
        for_each_entry(runs, put);
    }
}

impl PieceWriter<'_> {
    /// Puts the entries right where they are written from. Behind those are
    /// at first the ones of rows that get sorted.
    fn partition(&mut self, partition: usize) -> Result<()> {
        // A round is over long before 32 bits are too few.
        let mut counts = [0u32; PARTITION_ROWS];
        for found in self.found {
            count_entries(&found.runs[partition], &mut counts);
        }
        let step = 1 << (LARGE_ROW_BITS - self.row_bits);
        let (next, lens, id_width) =
            ([0; PARTITION_ROWS], [0; PARTITION_ROWS], id_width(self.columns));
        let (buffer, directory) = self.rows.next(partition);
        let mut places = Places { counts, next, lens, step, id_width, end: buffer.len() };
        let groups = PARTITION_ROWS / step / GROUP_ROWS;
        let mut long = Vec::new();
        for group in 0..groups {
            let start = places.end;
            let value_lens = value_lens(self.row_bits, partition * groups + group);
            let mut entries = [0; GROUP_ROWS];
            for (nth, (entries, value_len)) in entries.iter_mut().zip(value_lens).enumerate() {
                let row = group * GROUP_ROWS + nth;
                *entries = places.count(row);
                match *entries {
                    0 => (),
                    1..LONG_ENTRIES => places.add(row, value_len, &mut Row::default()),
                    count => {
                        let sorted = step == 1 && count >= SORTED_ENTRIES;
                        long.push((row, value_len, Row { count, sorted, ..Row::default() }));
                    }
                }
            }
            directory.add_group(start, &entries);
        }
        for (row, value_len, place) in long.iter_mut().filter(|row| !row.2.sorted) {
            places.add(*row, *value_len, place);
        }
        let mut end = places.end;
        for (row, value_len, place) in long.iter_mut().filter(|row| row.2.sorted) {
            places.add(*row, *value_len, place);
        }
        // Entries are read eight bytes at a time.
        buffer.resize(places.end + 8)?;
        let out = buffer.bytes();
        for (found, &first) in self.found.iter().zip(self.first_columns) {
            let runs = &found.runs[partition];
            match id_width {
                2 => places.fill::<2>(runs, first, out),
                3 => places.fill::<3>(runs, first, out),
                _ => places.fill::<4>(runs, first, out),
            }
        }
        let id_bits = id_bits(self.columns);
        for (row, value_len, mut place) in long {
            if place.sorted {
                let value_len = usize::from(value_len);
                let entries = place.offset as usize..(place.offset + place.len) as usize;
                let numbers = entries.clone().step_by(value_len + id_width).map(|at| {
                    let (value, id) = split_entry(le64(&out[at..]), value_len, id_width);
                    value << id_bits | u64::from(id)
                });
                self.sorter.numbers.clear();
                self.sorter.numbers.extend(numbers);
                let numbers = self.sorter.sort(value_len, id_bits);
                // It is shorter than its entries were. Those of the rows
                // behind it are still to be read.
                let mut sorted = SortedRow::new(&mut out[end..entries.end]);
                sorted.put(numbers);
                place = sorted.finish(end);
                end += place.len as usize;
            }
            directory.add_long(row, place);
        }
        buffer.resize(end)?;
        self.rows.flush(true)
    }
}

/// Fills in the bits of these tiles in the rows from `first` on.
fn fill_tile_rows(
    tiles: &[(u32, &Tile)],
    kernels: Kernels,
    first: usize,
    rows: &mut [u8],
) -> Result<()> {
    const LINE_WORDS: usize = 8;
    // 64 rows of 64 tiles are one word of each tile. A cache line of words
    // at a time: tiles are too far apart to keep theirs in the cache.
    let width = tile_row_len(tiles.len() as u32);
    for (nth, tiles) in tiles.chunks(64).enumerate() {
        let bytes = tiles.len().div_ceil(8);
        for (line, rows) in rows.chunks_exact_mut(LINE_WORDS * 64 * width).enumerate() {
            let mut squares = [[0; LINE_WORDS]; 64];
            for (words, (_, tile)) in squares.iter_mut().zip(tiles) {
                let bits = &tile.bits[first / 32 + 2 * LINE_WORDS * line..];
                let bits: &[[u32; 2]; LINE_WORDS] = bits.as_chunks().0.first_chunk().unwrap();
                *words = bits.map(|[low, high]| u64::from(high) << 32 | u64::from(low));
            }
            (kernels.transpose)(&mut squares);
            for (at, row) in rows.chunks_exact_mut(width).enumerate() {
                let bits = squares[at % 64][at / 64].to_le_bytes();
                row[8 * nth..][..bytes].copy_from_slice(&bits[..bytes]);
            }
        }
    }
    Ok(())
}

/// Merges the pieces of a build. A file cut by the end of a round is in two
/// or more of them, whole in none, and complete with the one that has its size.
fn merge_pieces(
    path: &Path,
    source: [u8; 32],
    inputs: &[Input],
    pieces: &[Segment],
    workers: usize,
) -> Result<()> {
    // Files get their ids in the order in which the pieces have them, so that
    // they go up within each piece but for the files that were cut.
    let (mut ids, mut entries) = (vec![None; inputs.len()], Vec::with_capacity(inputs.len()));
    let mut parts = Vec::new();
    for piece in pieces {
        let mut files = Vec::with_capacity(piece.file_count() as usize);
        for file in 0..piece.file_count() {
            let entry = piece.file(file)?;
            let (catalog_id, ..) = inputs[entry.catalog_id as usize];
            let id = *ids[entry.catalog_id as usize].get_or_insert_with(|| {
                entries.push(FileEntry { catalog_id, size: PARTIAL });
                entries.len() as u32 - 1
            });
            if entry.size != PARTIAL {
                entries[id as usize].size = entry.size;
            }
            files.push(id);
        }
        parts.push((piece, files));
    }
    if entries.len() != inputs.len() || entries.iter().any(|entry| entry.size == PARTIAL) {
        return Err(Error::Corrupt("pieces without some file"));
    }
    let parts: Vec<_> =
        parts.iter().map(|(segment, files)| Part { segment, files: Ids::Each(files) }).collect();
    let file = |file: u32| Ok(entries[file as usize]);
    merge(path, source, &parts, entries.len() as u32, &file, workers)
}
