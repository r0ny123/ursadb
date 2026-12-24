//! The first half of a build: every file is read once, hashed, and its
//! values are dealt out to partitions in memory.
//!
//! A value is dropped if a small table saw it a moment ago, which takes out
//! most repeats. The rest go to 4096 partitions, by way of one cache line per
//! partition and writes past the cache: 4096 places to append to are more
//! than the caches and the page tables would bear otherwise.

use crate::input::{named, Input, Source};
use crate::kernels::{is_run, Kernels};
use crate::layout::*;
use crate::units::Chunking;
use crate::{Error, Result};
use memmap2::{Advice, MmapMut, MmapOptions};
use sha2::{Digest, Sha256};
use std::collections::hash_map::{Entry, HashMap};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;

/// Files are read this much at a time.
const BLOCK: usize = 2 << 20;
/// What memory is handed out in: a huge page, and one tile's bits.
pub(crate) const PIECE: usize = 2 << 20;
/// A tile has a bit for each three-byte value.
pub(crate) const TILE_WORDS: usize = 1 << (LARGE_ROW_BITS - 6);
const _: () = assert!(TILE_WORDS * 8 == PIECE && TILE.is_multiple_of(BLOCK));
/// Entries in a page of a partition, and in a cache line.
const PAGE_ENTRIES: usize = PAGE / 4;
const LINE_ENTRIES: usize = 16;
/// Entries name their column by its place in a range of this many.
pub(crate) const RANGE_COLUMNS: usize = 4096;
/// Smaller files are not worth storing as packed ones.
const PACKED_BYTES: usize = 1 << 20;
/// Of the table that drops repeats: small files use less of it, because
/// it is cleared for every file.
const REPEAT_BITS: u32 = 18;
/// About what a unit takes in the dictionary, and each file it is in.
const UNIT_BYTES: usize = 128;
const MEMBER_BYTES: usize = 16;

/// How much a worker reads at most before it indexes that.
fn block_len(chunking: Option<Chunking>) -> usize {
    BLOCK + chunking.map_or(OVERLAP, |chunking| (chunking.window + chunking.max) as usize)
}

/// The most memory one worker can take between two looks at the arena.
pub(crate) fn headroom(chunking: Option<Chunking>) -> usize {
    let block = block_len(chunking);
    // A chunk each, and what its seam with the one before repeats.
    let (units, seams) = chunking.map_or((0, 0), |chunking| {
        let chunks = block / chunking.min as usize + 1;
        (2 * chunks, 2 * chunks * chunking.window as usize)
    });
    // Per byte a value of four, and per two bytes a wide one.
    let values = 6 * (block + seams);
    // Every range of columns leaves each partition a page with room to spare:
    // the open one, those that fill up, and the one after them.
    let pages = (units / RANGE_COLUMNS + 2) * PARTITIONS * PAGE;
    // Its desk, a tile, and what is left of a piece.
    values + pages + 3 * PIECE
}

/// Memory that is handed out and taken back all at once.
pub(crate) struct Arena {
    start: *mut u8,
    taken: AtomicUsize,
    map: MmapMut,
}

// SAFETY: the arena itself only hands out distinct pieces of its memory.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

impl Arena {
    pub fn new(len: usize) -> io::Result<Self> {
        let mut map = MmapOptions::new().len(len + PIECE).no_reserve_swap().map_anon()?;
        #[cfg(target_os = "linux")]
        let _ = map.advise(Advice::HugePage);
        let skip = map.as_ptr().align_offset(PIECE);
        // SAFETY: `skip` is less than `PIECE`, which the map has to spare.
        let start = unsafe { map.as_mut_ptr().add(skip) };
        Ok(Self { start, taken: AtomicUsize::new(0), map })
    }

    pub fn taken(&self) -> usize {
        self.taken.load(Ordering::Relaxed) * PIECE
    }

    /// The caller owns the piece until [`Arena::reset`].
    fn take(&self) -> *mut u8 {
        let at = self.taken.fetch_add(1, Ordering::Relaxed) * PIECE;
        assert!(at + 2 * PIECE <= self.map.len(), "workers stop well before the arena is full");
        // SAFETY: within the map, as just checked.
        unsafe { self.start.add(at) }
    }

    /// Takes everything back. Nothing may use it any more, hence `mut`.
    pub fn reset(&mut self) {
        *self.taken.get_mut() = 0;
    }
}

/// A stretch of one partition's entries, all of one range of columns.
pub(crate) struct Run {
    data: *const u32,
    len: u32,
    pub range: u32,
}

// SAFETY: runs are written before they are listed and only read after.
unsafe impl Send for Run {}
unsafe impl Sync for Run {}

impl Run {
    /// Each entry is, from the top, the low 12 bits of the row, the place of
    /// the column in its range, and the suffix.
    ///
    /// # Safety
    ///
    /// The arena must not have been reset.
    pub unsafe fn entries(&self) -> &[u32] {
        std::slice::from_raw_parts(self.data, self.len as usize)
    }
}

#[repr(align(64))]
struct Line([u32; LINE_ENTRIES]);

/// What a worker looks up for every value. All in one huge page, because
/// small ones would be more than a processor keeps the addresses of.
struct Desk {
    lines: [Line; PARTITIONS],
    /// Entries of each partition's open page, including those still in its line.
    fill: [u32; PARTITIONS],
    pages: [*mut u32; PARTITIONS],
    /// Slots of values it saw a moment ago; see [`Repeats`].
    recent: [u32; 1 << REPEAT_BITS],
}
const _: () = assert!(size_of::<Desk>() <= PIECE);

/// Deals entries out to partitions.
struct Scatter<'a> {
    arena: &'a Arena,
    lines: &'a mut [Line; PARTITIONS],
    fill: &'a mut [u32; PARTITIONS],
    pages: &'a mut [*mut u32; PARTITIONS],
    /// What is left of the piece pages are cut from.
    piece: *mut u8,
    left: usize,
    runs: Vec<Vec<Run>>,
    /// The most runs a partition has.
    longest: usize,
    ranges: Vec<Box<[u32; RANGE_COLUMNS]>>,
    /// The columns in the last range.
    columns: usize,
}

// SAFETY: its pointers are into the arena, to pages only it writes.
unsafe impl Send for Scatter<'_> {}

/// Copies a full line to where `to` points, past the caches where possible.
///
/// # Safety
///
/// `to` must be aligned to 64 bytes and valid for writing that many.
unsafe fn stream(to: *mut u32, line: &Line) {
    #[cfg(target_arch = "x86_64")]
    for part in 0..4 {
        use std::arch::x86_64::{__m128i, _mm_load_si128, _mm_stream_si128};
        let from = line.0.as_ptr().cast::<__m128i>().add(part);
        _mm_stream_si128(to.cast::<__m128i>().add(part), _mm_load_si128(from));
    }
    #[cfg(not(target_arch = "x86_64"))]
    to.copy_from_nonoverlapping(line.0.as_ptr(), LINE_ENTRIES);
}

impl<'a> Scatter<'a> {
    /// Gives `column` a place in the open range; returns it for [`Scatter::add`].
    fn column(&mut self, column: u32) -> u32 {
        if self.columns == RANGE_COLUMNS {
            self.close_range();
            self.ranges.push(Box::new([0; RANGE_COLUMNS]));
            self.columns = 0;
        }
        self.ranges.last_mut().unwrap()[self.columns] = column;
        self.columns += 1;
        self.columns as u32 - 1
    }

    // On its own the compiler keeps what the loop needs in registers.
    #[inline(never)]
    fn add(&mut self, places: &[u32], column: u32) {
        for &place in places {
            let partition = (row_of(place) >> 12) as usize;
            let entry = place << 20 | column << 8 | place >> 24;
            let fill = self.fill[partition] as usize;
            self.lines[partition].0[fill % LINE_ENTRIES] = entry;
            self.fill[partition] += 1;
            if (fill + 1).is_multiple_of(LINE_ENTRIES) {
                self.flush_line(partition);
            }
        }
    }

    /// Moves a partition's line, full or the last of its page, to the page.
    fn flush_line(&mut self, partition: usize) {
        let fill = self.fill[partition] as usize;
        let start = (fill - 1) / LINE_ENTRIES * LINE_ENTRIES;
        if start == 0 {
            if self.left == 0 {
                (self.piece, self.left) = (self.arena.take(), PIECE);
            }
            self.left -= PAGE;
            // SAFETY: the piece has `left` more bytes.
            self.pages[partition] = unsafe { self.piece.add(self.left).cast() };
        }
        // SAFETY: the page has room for `PAGE_ENTRIES`, whole lines of them.
        unsafe { stream(self.pages[partition].add(start), &self.lines[partition]) };
        if fill == PAGE_ENTRIES {
            self.close_page(partition);
        }
    }

    fn close_page(&mut self, partition: usize) {
        let range = self.ranges.len() as u32 - 1;
        let len = std::mem::take(&mut self.fill[partition]);
        self.runs[partition].push(Run { data: self.pages[partition], len, range });
        self.longest = self.longest.max(self.runs[partition].len());
    }

    fn close_range(&mut self) {
        for partition in 0..PARTITIONS {
            if !self.fill[partition].is_multiple_of(LINE_ENTRIES as u32) {
                self.flush_line(partition);
            }
            if self.fill[partition] != 0 {
                self.close_page(partition);
            }
        }
        // Streamed writes are seen by other threads in order only after this.
        #[cfg(target_arch = "x86_64")]
        // SAFETY: every x86-64 processor has it.
        unsafe {
            std::arch::x86_64::_mm_sfence()
        };
    }
}

/// Drops the values it saw a moment ago.
struct Repeats<'a> {
    slots: &'a mut [u32; 1 << REPEAT_BITS],
    /// How many bits of a place choose its slot.
    bits: u32,
}

impl Repeats<'_> {
    /// Forgets everything. `len` is how many values are to come.
    fn clear(&mut self, len: usize) {
        self.bits = (usize::BITS - len.leading_zeros() + 1).clamp(10, REPEAT_BITS);
        self.slots[..1 << self.bits].fill(0);
        // A value of place 0 would seem to be there. This one is never looked
        // for in the first slot.
        self.slots[0] = u32::MAX;
    }

    /// Passes the places of the values that start in the first `starts`
    /// bytes to `out`, a few thousand at a time.
    fn filter(&mut self, data: &[u8], starts: usize, mut out: impl FnMut(&[u32])) {
        const FULL: usize = 2048;
        if starts == 0 {
            return;
        }
        assert!(self.bits <= REPEAT_BITS && starts + 3 <= data.len());
        let shift = 32 - self.bits;
        let (mut kept, mut len) = ([0; FULL + 64], 0);
        for start in (0..starts).step_by(64) {
            let end = starts.min(start + 64);
            // A run has only values that were just seen.
            if end - start == 64 && start > 0 && is_run(data, start) {
                continue;
            }
            for bytes in data[start..end + 3].windows(4) {
                let place = place_of(bytes.try_into().unwrap());
                // SAFETY: that leaves no more than `REPEAT_BITS` of 32 bits.
                let slot = unsafe { self.slots.get_unchecked_mut((place >> shift) as usize) };
                // SAFETY: less than `FULL` before the block, which adds 64.
                unsafe { *kept.get_unchecked_mut(len) = place };
                len += usize::from(*slot != place);
                *slot = place;
            }
            if len >= FULL {
                out(&kept[..std::mem::take(&mut len)]);
            }
        }
        out(&kept[..len]);
    }
}

fn add_tile_bits(tile: &mut [u64; TILE_WORDS], data: &[u8]) {
    for bytes in data.windows(4) {
        let row = row_of(place_of(bytes.try_into().unwrap()));
        tile[row as usize / 64] |= 1 << (row % 64);
    }
    // The last three bytes have no fourth, and their row does not depend on it.
    if let Some(&[a, b, c]) = data.last_chunk() {
        let row = row_of(place_of([a, b, c, 0]));
        tile[row as usize / 64] |= 1 << (row % 64);
    }
}

pub(crate) struct Tile {
    pub file: u32,
    bits: *mut [u64; TILE_WORDS],
}

// SAFETY: a tile is written by one worker and only read once it is done.
unsafe impl Send for Tile {}
unsafe impl Sync for Tile {}

impl Tile {
    /// # Safety
    ///
    /// The arena must not have been reset.
    pub unsafe fn bits(&self) -> &[u64; TILE_WORDS] {
        &*self.bits
    }
}

/// How the values of a file are stored.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Unknown,
    Plain,
    Packed,
}

struct Open {
    input: u32,
    source: Source,
    hasher: Sha256,
    size: u64,
    kind: Kind,
    /// Bytes at the front of the block that were read before.
    held: usize,
    /// In a chunked build, how many of them are of the chunk before.
    before: usize,
}

/// A file as far as it was read: without a size and a hash if more is to come.
pub(crate) type Seen = (u32, Option<(u64, [u8; 32])>);

/// What one worker found in one round.
#[derive(Default)]
pub(crate) struct Found {
    pub files: Vec<Seen>,
    /// By partition.
    pub runs: Vec<Vec<Run>>,
    /// The columns, inputs or units, of each range.
    pub ranges: Vec<Box<[u32; RANGE_COLUMNS]>>,
    pub tiles: Vec<Tile>,
    /// The row of each column's last three bytes, above the column.
    pub tails: Vec<u64>,
    /// Unit above, input below.
    pub members: Vec<u64>,
}

/// The units of the round, by their SHA-256.
#[derive(Default)]
pub(crate) struct Dictionary {
    pub units: HashMap<[u8; 32], u32>,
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

impl Scan<'_> {
    fn round_over(&self, scatter: &Scatter) -> bool {
        let units = match self.chunking {
            Some(_) => {
                let dictionary = self.dictionary.lock().unwrap();
                UNIT_BYTES * dictionary.units.len() + MEMBER_BYTES * dictionary.members
            }
            None => 0,
        };
        if scatter.longest >= self.longest || self.arena.taken() + units >= self.limit {
            self.full.store(true, Ordering::Relaxed);
        }
        self.full.load(Ordering::Relaxed) || self.failed.load(Ordering::Relaxed)
    }
}

/// What a worker keeps from one round to the next.
pub(crate) struct Worker {
    block: Vec<u8>,
    masks: Vec<u64>,
    places: Vec<u32>,
    open: Option<Open>,
}

impl Worker {
    pub fn new(chunking: Option<Chunking>) -> Self {
        let block = vec![0; block_len(chunking)];
        Self { block, masks: Vec::new(), places: Vec::new(), open: None }
    }

    /// Whether it stopped in the middle of a file.
    pub fn is_reading(&self) -> bool {
        self.open.is_some()
    }

    /// Reads until there are no more inputs or the round is over.
    pub fn round(&mut self, scan: &Scan) -> Result<Found> {
        let mut round = Round::new(scan);
        let mut result = Ok(());
        while result.is_ok() && !scan.round_over(&round.scatter) {
            if self.open.is_none() {
                let next = scan.next.fetch_add(1, Ordering::Relaxed);
                let Some(&input) = scan.order.get(next) else {
                    break;
                };
                self.open = Some(Open::new(scan, input)?);
            }
            result = self.read_block(&mut round);
        }
        if result.is_err() {
            scan.failed.store(true, Ordering::Relaxed);
        }
        result?;
        round.found.files.extend(self.open.as_ref().map(|open| (open.input, None)));
        round.scatter.close_range();
        Ok(Found { runs: round.scatter.runs, ranges: round.scatter.ranges, ..round.found })
    }

    fn read_block(&mut self, round: &mut Round) -> Result<()> {
        let mut open = self.open.take().unwrap();
        let (_, path, form) = &round.scan.inputs[open.input as usize];
        let (read, last) =
            open.source.fill(&mut self.block[open.held..]).map_err(named(path, *form))?;
        let len = open.held + read;
        open.hasher.update(&self.block[open.held..len]);
        let first = open.size == 0;
        open.size += read as u64;
        let kept = match round.scan.chunking {
            Some(chunking) => self.index_chunks(round, &mut open, chunking, len, last)?,
            None => {
                self.index_block(round, &mut open, len, first, last);
                OVERLAP.min(len)
            }
        };
        if last {
            let hash = open.hasher.finalize().into();
            round.found.files.push((open.input, Some((open.size, hash))));
            return Ok(());
        }
        self.block.copy_within(len - kept..len, 0);
        open.held = kept;
        self.open = Some(open);
        Ok(())
    }

    /// Indexes the first `len` bytes of the block as the next of a file. The
    /// values that start in the last `OVERLAP` are left to the next block,
    /// if there is one.
    fn index_block(
        &mut self,
        round: &mut Round,
        open: &mut Open,
        len: usize,
        first: bool,
        last: bool,
    ) {
        let data = &self.block[..len];
        let starts = if last { len } else { len - OVERLAP };
        let column = round.scatter.column(open.input);
        if first {
            open.kind = Kind::Plain;
            if len >= PACKED_BYTES {
                let tile = round.open_tile(open.input);
                add_tile_bits(tile, data);
                let distinct: u32 = tile.iter().map(|word| word.count_ones()).sum();
                if distinct as usize >= starts / 2 {
                    open.kind = Kind::Packed;
                } else {
                    round.drop_tile();
                }
            }
            round.repeats.clear(if last { len } else { usize::MAX });
        }
        self.places.clear();
        wide_places(round.scan.kernels, data, starts, &mut self.masks, &mut self.places);
        round.scatter.add(&self.places, column);
        let starts = starts.min(len.saturating_sub(3));
        if open.kind == Kind::Plain {
            round.repeats.filter(data, starts, |places| round.scatter.add(places, column));
            if last {
                round.tail(data, open.input);
            }
            return;
        }
        for start in (0..starts).step_by(BLOCK / 64) {
            self.places.clear();
            let part = starts.min(start + BLOCK / 64) - start;
            (round.scan.kernels.samples)(&data[start..], part, &mut self.places);
            round.scatter.add(&self.places, column);
        }
        if first {
            return;
        }
        // The tile also gets what starts in the bytes kept for the next
        // block, so that it holds every literal that starts in it. A
        // round's first block of a file always opens a tile.
        let begins = open.size - len as u64;
        let tile = match round.found.tiles.last() {
            Some(tile) if tile.file == open.input && !begins.is_multiple_of(TILE as u64) => {
                // SAFETY: only this worker has the tile, and the arena is in use.
                unsafe { &mut *tile.bits }
            }
            _ => round.open_tile(open.input),
        };
        add_tile_bits(tile, data);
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
        let block = std::mem::take(&mut self.block);
        let data = &block[..len];
        let side = chunking.window as usize - 1;
        let mut at = open.before;
        while at < len {
            let rest = &data[at..];
            let Some(chunk) = chunking.cut(rest).or(last.then_some(rest.len())) else {
                break;
            };
            self.index_unit(round, open.input, &rest[..chunk], true)?;
            if open.before > 0 {
                let seam = chunking.seam(&data[..at + chunk], open.before, at);
                self.index_unit(round, open.input, seam, false)?;
            }
            (at, open.before) = (at + chunk, chunk.min(side));
        }
        self.block = block;
        Ok(len - (at - open.before))
    }

    fn index_unit(
        &mut self,
        round: &mut Round,
        input: u32,
        data: &[u8],
        is_chunk: bool,
    ) -> Result<()> {
        let key = Sha256::digest(data).into();
        let mut dictionary = round.scan.dictionary.lock().unwrap();
        let next = u32::try_from(dictionary.units.len()).ok().filter(|&next| next < u32::MAX);
        let next = next.ok_or(Error::Invalid("too many units for one segment"))?;
        let (unit, is_new) = match dictionary.units.entry(key) {
            Entry::Occupied(entry) => (*entry.get(), false),
            Entry::Vacant(entry) => (*entry.insert(next), true),
        };
        dictionary.members += 1;
        if is_new && is_chunk {
            dictionary.chunk_bytes += data.len() as u64;
        }
        drop(dictionary);
        round.found.members.push(u64::from(unit) << 32 | u64::from(input));
        if is_new {
            let column = round.scatter.column(unit);
            self.places.clear();
            wide_places(round.scan.kernels, data, data.len(), &mut self.masks, &mut self.places);
            round.scatter.add(&self.places, column);
            if data.len() > 3 {
                round.repeats.clear(data.len());
                let starts = data.len() - 3;
                round.repeats.filter(data, starts, |places| round.scatter.add(places, column));
            }
            round.tail(data, unit);
        }
        Ok(())
    }
}

impl Open {
    fn new(scan: &Scan, input: u32) -> io::Result<Self> {
        let (_, path, form) = &scan.inputs[input as usize];
        let source = Source::open(path, *form).map_err(|error| {
            scan.failed.store(true, Ordering::Relaxed);
            named(path, *form)(error)
        })?;
        let (hasher, kind) = (Sha256::new(), Kind::Unknown);
        Ok(Self { input, source, hasher, size: 0, kind, held: 0, before: 0 })
    }
}

/// One worker's part of a round.
struct Round<'a> {
    scan: &'a Scan<'a>,
    scatter: Scatter<'a>,
    repeats: Repeats<'a>,
    /// The memory of a tile that was opened in vain.
    spare: Option<*mut [u64; TILE_WORDS]>,
    found: Found,
}

impl<'a> Round<'a> {
    fn new(scan: &'a Scan<'a>) -> Self {
        // SAFETY: a piece is large enough and aligned to its own size, and
        // any bytes make numbers.
        let desk = unsafe { &mut *scan.arena.take().cast::<Desk>() };
        desk.fill.fill(0);
        let scatter = Scatter {
            arena: &scan.arena,
            lines: &mut desk.lines,
            fill: &mut desk.fill,
            pages: &mut desk.pages,
            piece: std::ptr::null_mut(),
            left: 0,
            runs: (0..PARTITIONS).map(|_| Vec::new()).collect(),
            longest: 0,
            ranges: vec![Box::new([0; RANGE_COLUMNS])],
            columns: 0,
        };
        let mut repeats = Repeats { slots: &mut desk.recent, bits: 0 };
        // For the rest of a file that another round began.
        repeats.clear(usize::MAX);
        Self { scan, scatter, repeats, spare: None, found: Found::default() }
    }

    fn tail(&mut self, data: &[u8], column: u32) {
        if let Some(&[a, b, c]) = data.last_chunk() {
            let row = row_of(place_of([a, b, c, 0]));
            self.found.tails.push(u64::from(row) << 32 | u64::from(column));
        }
    }

    fn open_tile(&mut self, file: u32) -> &mut [u64; TILE_WORDS] {
        let bits = self.spare.take().unwrap_or_else(|| self.scan.arena.take().cast());
        self.found.tiles.push(Tile { file, bits });
        // SAFETY: a piece is as large as a tile and aligned to its own size,
        // and nothing else has it.
        let bits = unsafe { &mut *bits };
        bits.fill(0);
        bits
    }

    /// Takes back the last tile.
    fn drop_tile(&mut self) {
        self.spare = self.found.tiles.pop().map(|tile| tile.bits);
    }
}

/// Appends the places of the wide values that start in the first `starts`
/// bytes, without most repeats.
fn wide_places(
    kernels: Kernels,
    data: &[u8],
    starts: usize,
    masks: &mut Vec<u64>,
    out: &mut Vec<u32>,
) {
    masks.clear();
    (kernels.wide_masks)(data, masks);
    let mut recent = [0; 64];
    for (nth, &mask) in masks.iter().enumerate() {
        // Two, four and six bytes further on the same must hold.
        let next = masks.get(nth + 1).copied().unwrap_or(0);
        let ahead = |by: u32| mask >> by | next << (64 - by);
        let mut found = mask & ahead(2) & ahead(4) & ahead(6);
        while found != 0 {
            let at = 64 * nth + found.trailing_zeros() as usize;
            found &= found - 1;
            if at < starts {
                let value = wide_value(data[at..at + 8].try_into().unwrap());
                let place = place_of(value.expect("the masks say so"));
                let slot = &mut recent[(place >> 26) as usize];
                if *slot != place {
                    *slot = place;
                    out.push(place);
                }
            }
        }
    }
}
