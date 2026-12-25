//! The first half of a build: every file is read once, and its entries are
//! dealt out to partitions in memory.
//!
//! A kernel finds them and drops most repeats. They go to 4096 partitions by
//! way of one cache line per partition and writes past the cache: 4096 places
//! to append to are more than the caches and the page tables would bear
//! otherwise.

use crate::input::{named, Input, Source};
use crate::kernels::{Kept, Kernels, Part, Repeats, BEHIND, SAMPLED};
use crate::layout::*;
use crate::units::Chunking;
use crate::{Error, Result};
use memmap2::{Advice, MmapOptions, MmapRaw};
use sha2::{Digest, Sha256};
use std::collections::hash_map::{Entry, HashMap};
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Files are read this much at a time.
const BLOCK: usize = 2 << 20;
/// In front of what was read are the two bytes before it in the file, or
/// two zeros at its start.
const BEFORE: usize = 2;
/// What memory is handed out in: a huge page, and one tile's bits.
pub(crate) const PIECE: usize = 2 << 20;
const _: () = assert!(TILE_WORDS * 4 == PIECE && TILE.is_multiple_of(BLOCK));
/// Words in a page of a partition, and in a cache line.
const PAGE_WORDS: usize = PAGE / 4;
const LINE_WORDS: usize = 16;
/// Smaller files are not worth storing as packed ones.
const PACKED_BYTES: usize = 1 << 20;
/// A file is packed if at least half of all three bytes in a row are
/// different. Two of three rows are used, and `SAMPLED` of 256 are sampled, so
/// that is a different sampled row for every so many bytes.
const SAMPLED_BYTES: usize = 2 * 3 * 256 / (2 * SAMPLED as usize);
/// About what a unit takes in the dictionary, and each file it is in.
const UNIT_BYTES: usize = 128;
const MEMBER_BYTES: usize = 16;
/// The most columns a worker can have in one round.
const COLUMNS: usize = (1 << 32) / PAGE_WORDS;
/// In the low four bits of a word: it is no entry, but has a column above.
const MARKER: u32 = 15;

/// How much a worker reads at most before it indexes that.
fn block_len(chunking: Option<Chunking>) -> usize {
    BLOCK + chunking.map_or(OVERLAP, |chunking| (chunking.window + chunking.max) as usize)
}

/// The most columns that takes: a file, or chunks and a seam for each.
fn block_columns(chunking: Option<Chunking>) -> usize {
    let units = |chunking: Chunking| 2 * (block_len(Some(chunking)) / chunking.min as usize + 1);
    chunking.map_or(1, units)
}

/// The most memory one worker can take between two looks at the arena.
pub(crate) fn headroom(chunking: Option<Chunking>) -> usize {
    let seams = chunking.map_or(0, |some| block_columns(chunking) * some.window as usize);
    // Per byte an entry and a marker.
    let words = 2 * (block_len(chunking) + seams);
    // Its desk, a tile, and what is left of a piece.
    4 * words + PARTITIONS * PAGE + 3 * PIECE
}

/// Memory that is handed out and taken back all at once.
pub(crate) struct Arena {
    /// Raw, because a reference to all of it would be one to every piece.
    map: MmapRaw,
    /// How many pieces.
    taken: AtomicUsize,
}

impl Arena {
    pub fn new(len: usize) -> io::Result<Self> {
        let map = MmapOptions::new().len(len + PIECE).no_reserve_swap().map_anon()?;
        let map = MmapRaw::from(map);
        #[cfg(target_os = "linux")]
        let _ = map.advise(Advice::HugePage);
        Ok(Self { map, taken: AtomicUsize::new(0) })
    }

    pub fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed) * PIECE
    }

    /// Hands out the next piece, aligned to its own size, with whatever is
    /// in it.
    #[allow(clippy::mut_from_ref)]
    fn take(&self) -> &mut [u32; PIECE / 4] {
        let nth = self.taken.fetch_add(1, Ordering::Relaxed);
        let start = self.map.as_mut_ptr();
        let skipped = start.addr().next_multiple_of(PIECE) - start.addr();
        let at = skipped + nth * PIECE;
        assert!(at + PIECE <= self.map.len(), "workers stop well before the arena is full");
        // SAFETY: this is in the map, whose bytes make numbers, and aligned.
        // `nth` was nobody's before and is nobody else's until `reset`, which
        // cannot be called while a piece is borrowed.
        unsafe { &mut *start.add(at).cast() }
    }

    /// Takes everything back.
    pub fn reset(&mut self) {
        *self.taken.get_mut() = 0;
    }
}

/// A stretch of what one worker has for a partition.
pub(crate) type Run<'a> = &'a [u32];

/// Asks for a cache line some time before it is needed.
#[inline(always)]
pub(crate) fn fetch<T>(line: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
        // SAFETY: a hint, for which any address will do.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(line.cast()) };
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = line;
}

/// Counts the entries that one worker found, by the low 12 bits of the
/// numbers of their rows.
#[inline(never)]
pub(crate) fn count_entries(runs: &[Run], counts: &mut [u32; PARTITION_ROWS]) {
    for (nth, run) in runs.iter().enumerate() {
        let next = runs.get(nth + 1).unwrap_or(run);
        for (line, words) in run.chunks(LINE_WORDS).enumerate() {
            // A processor cannot foresee where the next run is.
            fetch(next.as_ptr().wrapping_add(line * LINE_WORDS));
            for word in words {
                counts[(word >> 20) as usize] += u32::from(word % 16 != MARKER);
            }
        }
    }
}

/// Calls `each` for the entries of a partition that one worker found, column
/// by column, with the column, the [`key_of`](crate::kernels::key_of), and
/// the word that follows some time after it, or if there is none, its own.
#[inline(always)]
pub(crate) fn for_each_entry(runs: &[Run], mut each: impl FnMut(u32, u32, u32)) {
    const SOON: usize = 16;
    let mut column = 0;
    let mut add = |word: u32, soon: u32| {
        if word % 16 == MARKER {
            column = word >> 4;
        } else {
            column += word % 16;
            each(column, word, soon);
        }
    };
    for words in runs {
        let (most, last) = words.split_at(words.len().saturating_sub(SOON));
        most.iter()
            .zip(&words[words.len() - most.len()..])
            .for_each(|(&word, &soon)| add(word, soon));
        last.iter().for_each(|&word| add(word, word));
    }
}

#[repr(align(64))]
struct Line([u32; LINE_WORDS]);

/// What a worker looks up for every entry. All in one huge page, because
/// small ones would be more than a processor keeps the addresses of.
struct Desk {
    lines: [Line; PARTITIONS],
    /// Per partition the column of its last entry and, in the low 10 bits,
    /// the words of its open page, including those still in its line.
    states: [u32; PARTITIONS],
    repeats: Repeats,
    kept: Kept,
}
const _: () = assert!(size_of::<Desk>() <= PIECE && align_of::<Desk>() <= PIECE);

type Page = [u32; PAGE_WORDS];

/// Deals entries out to partitions, as words of 32 bits: the key of the
/// entry, and in its spare bits how many columns after that of the
/// partition's last entry its own is. If that is too many for them, a word
/// before it has the column.
struct Scatter<'a> {
    arena: &'a Arena,
    lines: &'a mut [Line; PARTITIONS],
    states: &'a mut [u32; PARTITIONS],
    /// The open page of each partition that has one.
    pages: Vec<Option<&'a mut Page>>,
    /// What is left of the piece pages are cut from.
    free: std::slice::IterMut<'a, Page>,
    runs: Vec<Vec<Run<'a>>>,
    /// The most runs a partition has.
    longest: usize,
}

/// Copies a line to `to`, past the caches where possible.
///
/// # Safety
///
/// Before `to` is read, there has to be a fence for streamed writes.
unsafe fn stream(to: &mut [u32; LINE_WORDS], line: &Line) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{__m128i, _mm_load_si128, _mm_stream_si128};
        let (to, from) = (to.as_mut_ptr().cast::<__m128i>(), line.0.as_ptr().cast::<__m128i>());
        assert!(to.is_aligned());
        for part in 0..4 {
            // SAFETY: both have four times 16 bytes, and both are aligned.
            unsafe { _mm_stream_si128(to.add(part), _mm_load_si128(from.add(part))) };
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    to.copy_from_slice(&line.0);
}

impl<'a> Scatter<'a> {
    // On its own the compiler keeps what the loop needs in registers.
    #[inline(never)]
    fn add(&mut self, kept: &Kept, column: u32) {
        for (&key, &partition) in kept.keys[..kept.len].iter().zip(&kept.partitions) {
            let partition = usize::from(partition) % PARTITIONS;
            let step = column - self.states[partition] / PAGE_WORDS as u32;
            if step < MARKER {
                self.push(partition, column, key | step);
            } else {
                self.push(partition, column, column << 4 | MARKER);
                self.push(partition, column, key);
            }
        }
    }

    #[inline(always)]
    fn push(&mut self, partition: usize, column: u32, word: u32) {
        let fill = self.states[partition] as usize % PAGE_WORDS;
        self.lines[partition].0[fill % LINE_WORDS] = word;
        let fill = fill + 1;
        self.states[partition] = column * PAGE_WORDS as u32 + (fill % PAGE_WORDS) as u32;
        if fill.is_multiple_of(LINE_WORDS) {
            self.flush_line(partition, fill);
        }
    }

    /// Moves a partition's line to its page, which then has `fill` words.
    fn flush_line(&mut self, partition: usize, fill: usize) {
        let arena = self.arena;
        let page = self.pages[partition].get_or_insert_with(|| {
            if self.free.len() == 0 {
                self.free = arena.take().as_chunks_mut().0.iter_mut();
            }
            self.free.next_back().unwrap()
        });
        let line = &mut page.as_chunks_mut().0[(fill - 1) / LINE_WORDS];
        // SAFETY: `close` has the fence, and nobody gets to read it before.
        unsafe { stream(line, &self.lines[partition]) };
        if fill == PAGE_WORDS {
            self.close_page(partition, fill);
        }
    }

    fn close_page(&mut self, partition: usize, fill: usize) {
        let page: &'a Page = self.pages[partition].take().unwrap();
        let runs = &mut self.runs[partition];
        runs.push(&page[..fill]);
        self.longest = self.longest.max(runs.len());
    }

    fn close(mut self) -> Vec<Vec<Run<'a>>> {
        for partition in 0..PARTITIONS {
            let fill = self.states[partition] as usize % PAGE_WORDS;
            if !fill.is_multiple_of(LINE_WORDS) {
                self.flush_line(partition, fill);
            }
            if fill != 0 {
                self.close_page(partition, fill);
            }
        }
        // Streamed writes are seen by other threads in order only after this.
        // SAFETY: every x86-64 processor has it.
        #[cfg(target_arch = "x86_64")]
        unsafe {
            std::arch::x86_64::_mm_sfence()
        };
        self.runs
    }
}

pub(crate) struct Tile<'a> {
    pub file: u32,
    pub bits: &'a mut [u32; TILE_WORDS],
}

struct Open {
    input: u32,
    /// Its place among the files of the worker's round.
    file: u32,
    source: Source,
    size: u64,
    /// Whether it is stored as a packed file, once its first block tells.
    packed: Option<bool>,
    /// Bytes at the front of the block that were read before.
    held: usize,
    /// In a chunked build, how many of them are of the chunk before.
    before: usize,
}

/// What one worker found in one round. It numbers its files and its columns,
/// and those numbers go up in the order it came across them.
#[derive(Default)]
pub(crate) struct Found<'a> {
    /// The inputs, and their sizes. If more of one is to come, it has none.
    pub files: Vec<(u32, Option<u64>)>,
    /// Files, or the units that this worker was the first to find.
    pub columns: u32,
    /// By partition.
    pub runs: Vec<Vec<Run<'a>>>,
    pub tiles: Vec<Tile<'a>>,
    /// Which unit is in which of the files: the worker and its number for it.
    pub members: Vec<(u64, u32)>,
}

/// The units of the round, by their SHA-256.
#[derive(Default)]
pub(crate) struct Dictionary {
    /// The worker above, its number for it below.
    units: HashMap<[u8; 32], u64>,
    pub chunk_bytes: u64,
    /// How often a unit was found in a file.
    members: usize,
}

/// What the workers of a build share.
pub(crate) struct Scan<'a> {
    pub inputs: &'a [Input],
    /// The inputs to read, in this order.
    pub order: Vec<u32>,
    pub next: AtomicUsize,
    pub arena: Arena,
    /// The round ends once this much of the arena is taken.
    pub limit: usize,
    /// It also ends once a worker has this many runs in one partition, which
    /// is written as a whole.
    pub longest: usize,
    pub full: AtomicBool,
    pub chunking: Option<Chunking>,
    pub dictionary: Mutex<Dictionary>,
    pub kernels: Kernels,
    pub failed: AtomicBool,
}

/// What a worker keeps from one round to the next.
pub(crate) struct Worker {
    number: u32,
    block: Vec<u8>,
    unit: Vec<u8>,
    open: Option<Open>,
}

impl Worker {
    pub fn new(number: usize, chunking: Option<Chunking>) -> Self {
        let block = vec![0; BEFORE + block_len(chunking) + BEHIND];
        Self { number: number as u32, block, unit: Vec::new(), open: None }
    }

    /// Whether it stopped in the middle of a file.
    pub fn is_reading(&self) -> bool {
        self.open.is_some()
    }

    /// Reads until there are no more inputs or the round is over.
    pub fn round<'a>(&mut self, scan: &'a Scan) -> Result<Found<'a>> {
        let mut round = Round::new(scan);
        if let Some(open) = &mut self.open {
            open.file = round.add_file(open.input);
        }
        let mut read = || -> Result<()> {
            while !round.is_over() && self.read_block(&mut round)? {}
            Ok(())
        };
        let result = read();
        if result.is_err() {
            scan.failed.store(true, Ordering::Relaxed);
        }
        result.map(|()| Found { runs: round.scatter.close(), ..round.found })
    }

    /// Reads and indexes a block. Returns false if there is nothing to read.
    fn read_block(&mut self, round: &mut Round) -> Result<bool> {
        let mut open = match self.open.take() {
            Some(open) => open,
            None => {
                let next = round.scan.next.fetch_add(1, Ordering::Relaxed);
                let Some(&input) = round.scan.order.get(next) else {
                    return Ok(false);
                };
                self.block[..BEFORE].fill(0);
                round.open(input)?
            }
        };
        let (_, path, form) = &round.scan.inputs[open.input as usize];
        let end = self.block.len() - BEHIND;
        let buffer = &mut self.block[BEFORE + open.held..end];
        let (read, last) = open.source.fill(buffer).map_err(named(path, *form))?;
        let len = open.held + read;
        open.size += read as u64;
        let kept = match round.scan.chunking {
            Some(chunking) => self.index_chunks(round, &mut open, chunking, len, last)?,
            None => {
                self.index_block(round, &mut open, len, last);
                OVERLAP.min(len)
            }
        };
        if last {
            round.found.files[open.file as usize].1 = Some(open.size);
            return Ok(true);
        }
        self.block.copy_within(len - kept..BEFORE + len, 0);
        open.held = kept;
        self.open = Some(open);
        Ok(true)
    }

    /// Indexes the first `len` bytes of the block as the next of a file. The
    /// last `OVERLAP` are left to the next block, if there is one.
    fn index_block(&mut self, round: &mut Round, open: &mut Open, len: usize, last: bool) {
        let end = BEFORE + len;
        if last {
            self.block[end..][..BEHIND].fill(0);
        }
        let data = &self.block[..end + BEHIND];
        let centres = BEFORE..if last { end } else { end - OVERLAP };
        let packed = *open.packed.get_or_insert_with(|| {
            let packed = len >= PACKED_BYTES && round.is_packed(data, centres.clone());
            round.repeats.next(if last { len } else { usize::MAX });
            packed
        });
        if !packed {
            return round.scan(data, centres, Part::All, open.file);
        }
        round.scan(data, centres, Part::Common, open.file);
        // The tile also gets what starts in the bytes kept for the next
        // block, so that it holds every literal that starts in it. A round's
        // first block of a file always opens a tile.
        let (begins, mark) = (open.size - len as u64, round.scan.kernels.mark);
        let tiles = &mut round.found.tiles;
        let goes_on = !begins.is_multiple_of(TILE as u64);
        if !goes_on || tiles.last().is_none_or(|tile| tile.file != open.file) {
            let bits = round.scan.arena.take();
            bits.fill(0);
            tiles.push(Tile { file: open.file, bits });
        }
        mark(&data[BEFORE..end], tiles.last_mut().unwrap().bits);
    }

    /// Cuts what it can of the first `len` bytes of the block into chunks
    /// and indexes them. Returns how many bytes to keep for the next block.
    fn index_chunks(
        &mut self,
        round: &mut Round,
        open: &mut Open,
        chunking: Chunking,
        len: usize,
        last: bool,
    ) -> Result<usize> {
        let data = &self.block[BEFORE..BEFORE + len];
        let side = chunking.window as usize - 1;
        let mut at = open.before;
        while at < len {
            let rest = &data[at..];
            let Some(chunk) = chunking.cut(rest).or(last.then_some(rest.len())) else {
                break;
            };
            round.index_unit(self.number, open.file, &rest[..chunk], true, &mut self.unit)?;
            if open.before > 0 {
                let seam = chunking.seam(&data[..at + chunk], open.before, at);
                round.index_unit(self.number, open.file, seam, false, &mut self.unit)?;
            }
            (at, open.before) = (at + chunk, chunk.min(side));
        }
        Ok(len - (at - open.before))
    }
}

/// One worker's part of a round.
struct Round<'a> {
    scan: &'a Scan<'a>,
    scatter: Scatter<'a>,
    repeats: &'a mut Repeats,
    kept: &'a mut Kept,
    found: Found<'a>,
}

impl<'a> Round<'a> {
    fn new(scan: &'a Scan<'a>) -> Self {
        let piece: &'a mut [u32; PIECE / 4] = scan.arena.take();
        // SAFETY: the desk is all numbers, for which any bytes will do. The
        // piece is large enough, aligned to its own size and not used again.
        let desk: &'a mut Desk = unsafe { &mut *std::ptr::from_mut(piece).cast() };
        desk.states.fill(0);
        desk.repeats.reset();
        let scatter = Scatter {
            arena: &scan.arena,
            lines: &mut desk.lines,
            states: &mut desk.states,
            pages: (0..PARTITIONS).map(|_| None).collect(),
            free: [].iter_mut(),
            runs: (0..PARTITIONS).map(|_| Vec::new()).collect(),
            longest: 0,
        };
        let (repeats, kept) = (&mut desk.repeats, &mut desk.kept);
        Self { scan, scatter, repeats, kept, found: Found::default() }
    }

    fn is_over(&self) -> bool {
        let scan = self.scan;
        let units = match scan.chunking {
            Some(_) => {
                let dictionary = scan.dictionary.lock().unwrap();
                UNIT_BYTES * dictionary.units.len() + MEMBER_BYTES * dictionary.members
            }
            None => 0,
        };
        if self.scatter.longest >= scan.longest
            || scan.arena.taken() + units >= scan.limit
            || self.found.columns as usize + block_columns(scan.chunking) > COLUMNS
        {
            scan.full.store(true, Ordering::Relaxed);
        }
        scan.full.load(Ordering::Relaxed) || scan.failed.load(Ordering::Relaxed)
    }

    fn open(&mut self, input: u32) -> Result<Open> {
        let (_, path, form) = &self.scan.inputs[input as usize];
        let source = Source::open(path, *form).map_err(named(path, *form))?;
        let file = self.add_file(input);
        Ok(Open { input, file, source, size: 0, packed: None, held: 0, before: 0 })
    }

    fn add_file(&mut self, input: u32) -> u32 {
        self.found.files.push((input, None));
        let files = self.found.files.len() as u32;
        if self.scan.chunking.is_none() {
            self.found.columns = files;
        }
        files - 1
    }

    /// Finds entries of these centres, from the first one on, and takes the
    /// centres that are done off the range.
    fn find(&mut self, data: &[u8], centres: &mut Range<usize>, part: Part) {
        self.kept.len = 0;
        let scan = self.scan.kernels.scan;
        centres.start = scan(data, centres.clone(), part, self.repeats, self.kept);
    }

    /// Stores the entries of these centres.
    fn scan(&mut self, data: &[u8], mut centres: Range<usize>, part: Part, column: u32) {
        while !centres.is_empty() {
            self.find(data, &mut centres, part);
            self.scatter.add(self.kept, column);
        }
    }

    /// Whether these centres look like those of a packed file.
    fn is_packed(&mut self, data: &[u8], mut centres: Range<usize>) -> bool {
        let (len, mut seen) = (centres.len(), vec![0u8; 1 << 16]);
        self.repeats.next(0);
        while !centres.is_empty() {
            self.find(data, &mut centres, Part::Sampled);
            for (key, partition) in
                self.kept.keys[..self.kept.len].iter().zip(&self.kept.partitions)
            {
                let row = u32::from(*partition) << 12 | key >> 20;
                seen[row as usize / 256] |= 1 << (row % 256);
            }
        }
        seen.iter().map(|rows| rows.count_ones() as usize).sum::<usize>() * SAMPLED_BYTES >= len
    }

    /// Indexes a unit if it is a new one. `buffer` is there for its memory.
    fn index_unit(
        &mut self,
        worker: u32,
        file: u32,
        data: &[u8],
        is_chunk: bool,
        buffer: &mut Vec<u8>,
    ) -> Result<()> {
        let key = Sha256::digest(data).into();
        let next = u64::from(worker) << 32 | u64::from(self.found.columns);
        let mut dictionary = self.scan.dictionary.lock().unwrap();
        if u32::try_from(dictionary.units.len() + 1).is_err() {
            return Err(Error::Invalid("too many units for one segment"));
        }
        let (unit, is_new) = match dictionary.units.entry(key) {
            Entry::Occupied(entry) => (*entry.get(), false),
            Entry::Vacant(entry) => (*entry.insert(next), true),
        };
        dictionary.members += 1;
        if is_new && is_chunk {
            dictionary.chunk_bytes += data.len() as u64;
        }
        drop(dictionary);
        self.found.members.push((unit, file));
        if is_new {
            // What is around it differs from file to file, so there is nothing.
            buffer.clear();
            buffer.extend([0; BEFORE]);
            buffer.extend(data);
            buffer.extend([0; BEHIND]);
            self.repeats.next(data.len());
            self.found.columns += 1;
            self.scan(buffer, BEFORE..BEFORE + data.len(), Part::All, unit as u32);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::tests::entries;
    use crate::output::in_parallel;
    use std::collections::BTreeSet;

    /// Two workers, round after round in the same memory. Miri can tell if
    /// they ever share some of it.
    #[test]
    fn rounds_find_the_entries_of_every_file() {
        let dir = tempfile::tempdir().unwrap();
        let (mut files, mut inputs) = (Vec::new(), Vec::new());
        for (nth, len) in [0, 1, 7, 300, 900, 7500].into_iter().enumerate() {
            // Many entries of the same row, so that a partition fills pages.
            let some = (0..len).map(|at| [at as u8, b'b', b'a', b'c', (at >> 8) as u8]);
            let data = &some.collect::<Vec<_>>().concat()[..len];
            let path = dir.path().join(nth.to_string());
            std::fs::write(&path, data).unwrap();
            inputs.push((nth as u64, path, crate::Form::Raw));
            files.push([&[0; BEFORE], data, &[0; BEHIND]].concat());
        }
        let mut scan = Scan {
            inputs: &inputs,
            order: (0..files.len() as u32).collect(),
            next: AtomicUsize::new(0),
            arena: Arena::new(6 * PIECE).unwrap(),
            limit: 3 * PIECE,
            longest: usize::MAX,
            full: AtomicBool::new(false),
            chunking: None,
            dictionary: Mutex::default(),
            kernels: *Kernels::available().last().unwrap(),
            failed: AtomicBool::new(false),
        };
        let mut workers = [Worker::new(0, None), Worker::new(1, None)];
        let mut rest: BTreeSet<_> = (0..files.len()).collect();
        // Each round reads one at least.
        for _ in 0..files.len() {
            let round = in_parallel(workers.iter_mut(), |worker| worker.round(&scan)).unwrap();
            for found in &round {
                let mut entries_of = vec![BTreeSet::new(); found.files.len()];
                for (partition, runs) in found.runs.iter().enumerate() {
                    for_each_entry(runs, |column, word, _| {
                        entries_of[column as usize].insert((word & !15, partition as u16));
                    });
                }
                for (&(input, size), found) in found.files.iter().zip(entries_of) {
                    let data = &files[input as usize];
                    let end = data.len() - BEHIND;
                    assert_eq!(size, Some((end - BEFORE) as u64));
                    assert!(found == entries(data, BEFORE..end, Part::All), "file {input}");
                    assert!(rest.remove(&(input as usize)));
                }
            }
            scan.arena.reset();
            *scan.full.get_mut() = false;
        }
        assert!(rest.is_empty());
    }
}
