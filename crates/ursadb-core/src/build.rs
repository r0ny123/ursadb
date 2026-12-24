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
use crate::merge::{merge, Part};
use crate::output::{entry_len, for_entry_len, in_parallel, put_entry, unit_header, writers};
use crate::output::{Buffer, Entries, Output, Push, RowWriter, Tables, TileWriter, WRITE};
use crate::scan::{headroom, Arena, Found, Run, Scan, Tile, Worker, PIECE, RANGE_COLUMNS};
use crate::units::Chunking;
use crate::workdir::WorkDir;
use crate::{Error, FileEntry, Result, Segment};
use sha2::{Digest, Sha256};
use std::fs;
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

/// Builds the segment at `segment` from `inputs`. A file's id in the segment
/// is its position in the list.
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
        // Far more than any but a file made for it puts in one partition.
        longest: (limit / PARTITIONS * 32).max(16 << 20) / options.workers / PAGE,
        full: AtomicBool::new(false),
        chunking: options.chunking,
        dictionary: Mutex::default(),
        kernels: options.kernels,
        failed: AtomicBool::new(false),
    };
    let mut workers: Vec<_> = (0..options.workers).map(|_| Worker::new(options.chunking)).collect();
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
/// grows, but the range of one of its samples never changes.
fn fingerprint(
    inputs: &[Input],
    chunking: Option<Chunking>,
    workers: usize,
) -> Result<([u8; 32], Vec<u64>)> {
    let describe = |inputs: &[Input]| {
        let (mut text, mut sizes) = (Vec::new(), Vec::with_capacity(inputs.len()));
        for (id, path, form) in inputs {
            let stat = |tag| -> Result<[u64; 5]> {
                let stat = fs::metadata(path).map_err(named(path, *form))?;
                Ok([tag, 0, stat.len(), stat.mtime() as u64, stat.mtime_nsec() as u64])
            };
            let numbers = match *form {
                Form::Raw => stat(0)?,
                Form::Zstd => stat(1)?,
                Form::Pack { offset, len } => [2, offset, len, 0, 0],
            };
            // No path has a zero byte.
            text.extend(path.as_os_str().as_encoded_bytes());
            text.push(0);
            [*id].iter().chain(&numbers).for_each(|number| text.extend(number.to_le_bytes()));
            sizes.push(numbers[2]);
        }
        Ok((text, sizes))
    };
    let share = inputs.len().div_ceil(workers).max(1);
    let shares = in_parallel(inputs.chunks(share), describe)?;
    let mut hasher = Sha256::new_with_prefix(format!("{chunking:?}\n"));
    shares.iter().for_each(|(text, _)| hasher.update(text));
    let sizes = shares.into_iter().flat_map(|(_, sizes)| sizes).collect();
    Ok((hasher.finalize().into(), sizes))
}

/// Writes what a round found as a segment. If it is `whole`, that is the
/// segment asked for; otherwise the files go by their place in the inputs.
fn write_piece(
    path: &Path,
    source: [u8; 32],
    scan: &Scan,
    mut found: Vec<Found>,
    whole: bool,
    options: &BuildOptions,
) -> Result<()> {
    let mut files: Vec<_> = found.iter_mut().flat_map(|found| found.files.drain(..)).collect();
    files.sort_unstable_by_key(|file| file.0);
    // From an input's place in the list to its file id in the piece.
    // Even without inputs it has a place 0, which fills up the ranges.
    let mut file_of = vec![0u32; scan.inputs.len().max(1)];
    for (file, (input, _)) in files.iter().enumerate() {
        file_of[*input as usize] = file as u32;
    }
    let dictionary = scan.dictionary.lock().unwrap();
    let columns = match scan.chunking {
        Some(_) => dictionary.units.len(),
        None => {
            for found in &mut found {
                let ids = found.ranges.iter_mut().flat_map(|range| range.iter_mut());
                ids.for_each(|input| *input = file_of[*input as usize]);
                for tail in &mut found.tails {
                    *tail = *tail >> 32 << 32 | u64::from(file_of[*tail as u32 as usize]);
                }
            }
            files.len()
        }
    } as u32;
    let output = Output::create(path)?;
    let tiles: Vec<_> = found.iter().flat_map(|found| &found.tiles).collect();
    let tile_files: Vec<_> = tiles.iter().map(|tile| file_of[tile.file as usize]).collect();
    let tile_writer = TileWriter::new(&output, tiles.len() as u32);
    let runs = found.iter().flat_map(|found| found.runs.iter().flatten());
    // SAFETY: the arena is reset after this function.
    let entries: u64 = runs.map(|run| unsafe { run.entries() }.len() as u64).sum();
    let row_bits = if options.large { LARGE_ROW_BITS } else { row_bits_for(entries) };
    let next = AtomicUsize::new(0);
    // Partitions that follow each other in the file are faster to merge.
    let bytes = entries * entry_len(row_bits, columns) as u64;
    let batch = ((WRITE / 2 * PARTITIONS) as u64 / bytes.max(1)).clamp(1, 32) as usize;
    let directories = in_parallel(0..writers(options.workers), |thread| {
        // Half of the threads start with the tiles, so that some work while
        // others wait for the disk.
        if thread % 2 == 0 {
            tile_writer.run(|first, rows| fill_tile_rows(&tiles, first, rows))?;
        }
        let mut writer = PieceWriter {
            rows: RowWriter::new(&output, columns, row_bits, false),
            found: &found,
            columns,
            row_bits,
            placed: Buffer::default(),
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
    let mut tails: Vec<_> = found.iter_mut().flat_map(|found| found.tails.drain(..)).collect();
    tails.sort_unstable();
    let mut members: Vec<_> = found.iter_mut().flat_map(|found| found.members.drain(..)).collect();
    members.sort_unstable();
    members.dedup();
    let units = scan.chunking.map(|chunking| {
        let bytes = files.iter().filter_map(|file| file.1).map(|(size, _)| size).sum();
        let header = unit_header(chunking, columns, [bytes, dictionary.chunk_bytes]);
        move |push: &mut Push| write_members(&header, &members, &file_of, push)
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
            let (input, content) = files[file as usize];
            let (size, sha256) = content.unwrap_or((PARTIAL, [0; 32]));
            let place = u64::from(input);
            let catalog_id = if whole { scan.inputs[input as usize].0 } else { place };
            Ok(FileEntry { catalog_id, size, sha256 })
        },
        tails: &|top| {
            let from = |top: u32| tails.partition_point(|tail| tail >> 48 < u64::from(top));
            Ok(tails[from(top)..from(top + 1)].to_vec())
        },
        units: units.as_ref().map(|units| units as _),
    })
}

/// Writes where each unit's files start and then the files, from pairs of
/// a unit above and an input below, in order.
fn write_members(header: &[u8], members: &[u64], file_of: &[u32], push: &mut Push) -> Result<()> {
    push(header)?;
    // Every unit has a file, so each one's first member marks its start.
    for (at, member) in members.iter().enumerate() {
        if at == 0 || members[at - 1] >> 32 != member >> 32 {
            push(&(at as u64).to_le_bytes())?;
        }
    }
    push(&(members.len() as u64).to_le_bytes())?;
    members.iter().try_for_each(|&member| push(&file_of[member as u32 as usize].to_le_bytes()))
}

/// Writes the rows of a piece.
struct PieceWriter<'a> {
    rows: RowWriter<'a>,
    found: &'a [Found],
    columns: u32,
    row_bits: u32,
    /// The partition's entries, in the order of their rows.
    placed: Buffer,
}

impl PieceWriter<'_> {
    fn partition(&mut self, partition: usize) -> Result<()> {
        let runs = || {
            self.found.iter().flat_map(move |found| {
                found.runs[partition].iter().map(|run| (run, &found.ranges[run.range as usize]))
            })
        };
        // Numbers of 32 bits, which all fit in the first cache. A round is
        // over long before a partition has more entries than that.
        let mut counts = [0u32; PARTITION_ROWS];
        for (run, _) in runs() {
            // SAFETY: the arena is reset only after the piece is written.
            for entry in unsafe { run.entries() } {
                counts[(entry >> 20) as usize] += 1;
            }
        }
        let mut next = [0u32; PARTITION_ROWS];
        let mut starts = [0; PARTITION_ROWS + 1];
        for row in 0..PARTITION_ROWS {
            next[row] = starts[row] as u32;
            starts[row + 1] = starts[row] + counts[row] as usize;
        }
        let bytes = starts[PARTITION_ROWS] * entry_len(self.row_bits, self.columns);
        self.placed.resize(bytes);
        for (run, range) in runs() {
            for_entry_len!(
                self.row_bits,
                self.columns,
                place(run, range, &mut next, self.placed.bytes())
            );
        }
        let entries =
            Entries { counts: &counts.map(u64::from), starts: &starts, bytes: self.placed.bytes() };
        self.rows.partition(partition, 0..PARTITION_ROWS, entries, |_, _, _| Ok(()))
    }
}

/// Puts a run's entries where their rows go.
fn place<const SMALL: bool, const LEN: usize>(
    run: &Run,
    range: &[u32; RANGE_COLUMNS],
    next: &mut [u32; PARTITION_ROWS],
    out: &mut [u8],
) {
    // SAFETY: the arena is reset only after the piece is written.
    for &entry in unsafe { run.entries() } {
        let row = (entry >> 20) as usize;
        let column = range[(entry >> 8) as usize % RANGE_COLUMNS];
        put_entry::<SMALL, LEN>(out, next[row] as usize, row, entry as u8, column);
        next[row] += 1;
    }
}

/// Fills in the bits of these tiles in the rows from `first` on.
fn fill_tile_rows(tiles: &[&Tile], first: usize, rows: &mut [u8]) -> Result<()> {
    // 64 rows of 64 tiles are one word of each tile. A cache line of words
    // at a time: tiles are too far apart to keep theirs in the cache.
    let width = tile_row_len(tiles.len() as u32);
    for (nth, tiles) in tiles.chunks(64).enumerate() {
        let bytes = tiles.len().div_ceil(8);
        for (line, rows) in rows.chunks_exact_mut(LINE_WORDS * 64 * width).enumerate() {
            let mut squares = [[0; LINE_WORDS]; 64];
            for (words, tile) in squares.iter_mut().zip(tiles) {
                // SAFETY: the arena is reset only after the piece is written.
                let bits = unsafe { tile.bits() };
                *words = *bits[first / 64 + LINE_WORDS * line..].first_chunk().unwrap();
            }
            transpose(&mut squares);
            for (at, row) in rows.chunks_exact_mut(width).enumerate() {
                let bits = squares[at % 64][at / 64].to_le_bytes();
                row[8 * nth..][..bytes].copy_from_slice(&bits[..bytes]);
            }
        }
    }
    Ok(())
}

const LINE_WORDS: usize = 8;

/// Swaps rows and columns of some squares of 64 by 64 bits, side by side.
fn transpose(squares: &mut [[u64; LINE_WORDS]; 64]) {
    let (mut half, mut mask) = (32, 0xffff_ffffu64);
    while half > 0 {
        for rows in squares.chunks_exact_mut(2 * half) {
            let (upper, lower) = rows.split_at_mut(half);
            for (upper, lower) in upper.iter_mut().zip(lower) {
                for (upper, lower) in upper.iter_mut().zip(lower) {
                    let swap = (*upper >> half ^ *lower) & mask;
                    *upper ^= swap << half;
                    *lower ^= swap;
                }
            }
        }
        half /= 2;
        mask ^= mask << half;
    }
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
    let mut entries: Vec<Option<FileEntry>> = vec![None; inputs.len()];
    let mut parts = Vec::new();
    for piece in pieces {
        let mut files = Vec::with_capacity(piece.file_count() as usize);
        for file in 0..piece.file_count() {
            let entry = piece.file(file)?;
            files.push(entry.catalog_id as u32);
            if entry.size != PARTIAL {
                let catalog_id = inputs[entry.catalog_id as usize].0;
                entries[files[file as usize] as usize] = Some(FileEntry { catalog_id, ..entry });
            }
        }
        parts.push(Part { segment: piece, files });
    }
    let file = |file: u32| entries[file as usize].ok_or(Error::Corrupt("piece without a file"));
    merge(path, source, &parts, inputs.len() as u32, &file, workers)
}
