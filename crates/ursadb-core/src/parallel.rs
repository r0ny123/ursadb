//! Parallel builder: bounded memory, resumable, same bytes as the reference.
//!
//! ```text
//! files -> workers: scan, sort -> runs -> merge passes -> final merge -> segment
//! ```
//!
//! Workers take files in id order, read them a chunk at a time and buffer
//! their (gram, file) pairs. When the buffer is full they sort it and spill
//! it as a run (see `run.rs`), in the middle of a file if need be. Every run
//! thus covers a contiguous range of file ids, and the list of a gram over
//! several runs is their lists put end to end. While there are more
//! runs than one merge may read, the cheapest group of neighbours is merged
//! into one. In the final merge, workers each merge and encode whole
//! partitions, and one thread appends them to the segment in gram order.
//!
//! Memory: a worker holds its buffer of pairs (and as much again while
//! sorting) plus one 4 MiB chunk with its grams, some tens of megabytes,
//! however large the files. A merge holds one frame per run and the longest
//! posting list, 4 bytes per file. In the final merge every worker does,
//! a frame being 128 KiB, and the encoded partitions in flight are kept to
//! about half of what the workers' buffers took while scanning (`workers *
//! run_bytes / 2`), or to one partition if that alone is larger. The list
//! of inputs is held throughout, and in the final merge where each
//! partition starts in each run, 8 bytes per partition and run. Runs are
//! opened once each, however many workers read them.
//!
//! All state lives in a scratch directory the build creates for itself: the runs, a table of file sizes
//! and hashes, a manifest that gains a line whenever a run is complete, and
//! a checkpoint of the final merge. Starting the same build again continues
//! from there. Once the final merge has passed a partition it frees the
//! space that partition took up in the runs.
//!
//! A chunked build (see [`crate::units`]) first plans its units, in
//! `plan.rs`, and saves the plan in the scratch directory. The ids that
//! workers take and runs cover are then the units' ids followed by the
//! files', each plus the unit count. For a unit, a worker reads the file
//! that brings it in and buffers the g4 and w4 grams of the chunk or seam;
//! for a file, it does what it does in any build, for g3 grams only. The
//! final merge takes the unit count off the ids in the g3 lists.

mod plan;
mod radix;

use self::plan::Plan;
use self::radix::radix_sort;
use crate::compact::holds;
use crate::run::{self, key, key_of, RunReader, RunWriter, Unpacker};
use crate::writer::Partition;
use crate::{
    beside, entry_exists, grams, Chunking, Error, FileEntry, Form, Kind, Result, Segment,
    SegmentWriter, Slice, CAP_ALL, CAP_SIZE, PARTITIONS, PARTITION_BITS, SECTION_SIZES,
};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};

pub struct BuildOptions {
    /// What to index: `CAP_*` bits.
    pub caps: u32,
    /// Build only this part of gram space.
    pub slice: Option<Slice>,
    /// Scanning threads, and merging threads in the final merge; by default
    /// one per core, at most 8.
    pub workers: usize,
    /// Bytes of (gram, file) pairs a worker buffers before it spills a run.
    /// Sorting may take as much again.
    pub run_bytes: usize,
    /// The most runs one merge reads at once. An interrupted build cannot
    /// be continued with another value.
    pub fan_in: usize,
    /// Build a chunked segment, whose posting lists hold the units that
    /// files are cut into this way; see [`crate::units`].
    pub chunking: Option<Chunking>,
}

impl Default for BuildOptions {
    fn default() -> Self {
        // Each worker takes memory for its own buffer, so many cores must
        // not mean many buffers unasked.
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(8));
        let (run_bytes, fan_in) = (128 << 20, 256);
        Self { caps: CAP_ALL, slice: None, workers, run_bytes, fan_in, chunking: None }
    }
}

/// What a build wrote, in bytes. Work lost to a crash is not counted.
#[derive(Clone, Copy, Debug)]
pub struct BuildStats {
    /// Size of the finished segment.
    pub segment: u64,
    /// Runs spilled by the workers, and the file table.
    pub spilled: u64,
    /// Runs written by merge passes.
    pub merged: u64,
    /// The segment, with its directories and size column counted twice:
    /// they are spooled first and then copied into place.
    pub output: u64,
    /// The most disk in use at once, the unpublished segment included.
    pub peak_scratch: u64,
}

/// The final merge saves a checkpoint each time it has written this much.
const CHECKPOINT_BYTES: u64 = 64 << 20;
/// The least of a merged run worth a call to free its disk space.
const FREE_BYTES: u64 = 2 << 20;
/// A file table row: size, then sha256.
const ENTRY_LEN: usize = 40;
/// Files are scanned this many bytes at a time.
const CHUNK: usize = grams::HEAD;
// A g4 or w4 pair stores the 20 gram bits below the partition and a 12-bit relative id.
const RUN_FILE_LIMIT: u32 = 1 << PARTITION_BITS;

struct Run {
    id: u64,
    /// The files it completes. It may also hold the start of the file after
    /// them, and its own first file may have started in the runs before it.
    /// In a chunked build these are units, then files after the last unit.
    files: Range<u32>,
    bytes: u64,
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })?.sync_all()
}

/// Locks a working directory for as long as the returned file is open. A
/// symbolic link is refused: what is in the directory gets deleted.
pub(crate) fn lock_dir(dir: &Path) -> Result<File> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(Error::Invalid("scratch directory is not a directory"));
    }
    let lock = File::open(dir)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => {
            Err(Error::Invalid("the scratch directory is in use by another run"))
        }
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

/// Deletes the scratch directory of a build that published its segment.
/// The manifest goes last and the file table just before it, so that a
/// build stopped on the way can still tell the segment for its own: by the
/// table, or by reading the inputs again once it is gone. What has
/// vanished already counts as removed.
fn remove_scratch(dir: &Path) -> io::Result<()> {
    let done = |result: io::Result<()>| match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() != "manifest" && entry.file_name() != "files" {
            done(fs::remove_file(entry.path()))?;
        }
    }
    done(fs::remove_file(dir.join("files")))?;
    // The manifest must not go before the rest has.
    sync_dir(dir)?;
    done(fs::remove_file(dir.join("manifest")))?;
    done(fs::remove_dir(dir))?;
    sync_dir(beside(dir))
}

/// Whether `found` is the segment a build of `inputs` writes, as `table` or,
/// without it, the inputs read again say: the same files and an intact
/// segment, not necessarily the same bytes. Only a segment with their
/// capabilities, slice, chunking and catalog ids is worth reading them for.
/// An input that cannot be read is an error. (Segment::open has refused any
/// other format version already.)
fn ours(
    found: &Segment,
    inputs: &[(u64, PathBuf, Form)],
    options: &BuildOptions,
    table: Option<&[u8]>,
) -> io::Result<bool> {
    let BuildOptions { caps, slice, chunking, .. } = *options;
    let catalog_ids = (0..found.file_count()).map(|id| found.file_id(id).map(|(id, _)| id).ok());
    if found.units().map(|units| units.chunking) != chunking
        || found.capabilities() & CAP_ALL != caps
        || found.slice() != slice
        || !catalog_ids.eq(inputs.iter().map(|input| Some(input.0)))
    {
        return Ok(false);
    }
    let table = match table {
        Some(table) => table.to_vec(),
        None => read_table(inputs)?,
    };
    Ok(holds(found, caps, slice, entries(inputs, &table)) && found.verify().is_ok())
}

/// The file table of `inputs`, read again from them.
fn read_table(inputs: &[(u64, PathBuf, Form)]) -> io::Result<Vec<u8>> {
    let mut table = Vec::with_capacity(ENTRY_LEN * inputs.len());
    let mut buffer = vec![0; CHUNK];
    for (_, path, form) in inputs {
        let named = |e: io::Error| {
            io::Error::new(e.kind(), format!("{}: {e}", crate::input_name(path, *form)))
        };
        let mut file = crate::open_input(path, *form).map_err(named)?;
        let (mut hasher, mut size) = (Sha256::new(), 0u64);
        loop {
            let read = file.read(&mut buffer).map_err(named)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            size += read as u64;
        }
        table.extend_from_slice(&size.to_le_bytes());
        table.extend_from_slice(&hasher.finalize());
    }
    Ok(table)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    sync_dir(path.parent().unwrap())
}

/// Frees the first `to` bytes of a run file, of which `from` are free already.
fn free_prefix(path: &Path, from: u64, to: u64) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
        let punch = |file: File| {
            // SAFETY: a plain system call on a file descriptor we own.
            unsafe { libc::fallocate(file.as_raw_fd(), mode, from as i64, (to - from) as i64) }
        };
        to > from && OpenOptions::new().write(true).open(path).map(punch).is_ok_and(|rc| rc == 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (path, from, to);
        false
    }
}

/// The scratch directory: its live runs and the byte counts.
struct Scratch {
    dir: PathBuf,
    /// The directory itself, locked for as long as the build runs.
    _lock: File,
    manifest: File,
    /// In merge order: ascending by file range, and where two hold parts of
    /// one file, the older first.
    runs: Vec<Run>,
    next_id: u64,
    spilled: u64,
    merged: u64,
    disk: u64,
    peak: u64,
}

impl Scratch {
    /// Opens the scratch directory of the build named by `fingerprint`, or
    /// starts it. Leftovers of interrupted work are deleted.
    fn open(dir: &Path, fingerprint: &str, table_len: u64) -> Result<Self> {
        fs::create_dir_all(dir)?;
        sync_dir(dir.parent().unwrap())?;
        let lock = lock_dir(dir)?;
        let path = dir.join("manifest");
        let header = format!("s2-build 5 {fingerprint}\n");
        if !path.try_exists()? {
            // Everything else in the directory is deleted below and at the
            // end, so it must be ours: new, or left before the manifest was.
            for entry in fs::read_dir(dir)? {
                if entry?.file_name() != "manifest.tmp" {
                    return Err(Error::Invalid("scratch directory holds something else"));
                }
            }
            write_atomic(&path, header.as_bytes())?;
        }
        let text = fs::read_to_string(&path)?;
        // A crash can cut the last line short; drop it.
        let text = &text[..text.rfind('\n').map_or(0, |at| at + 1)];
        if !text.starts_with(&header) {
            return Err(Error::Invalid(
                "scratch directory is incompatible or belongs to another build; delete it to start over",
            ));
        }
        let manifest = OpenOptions::new().append(true).open(&path)?;
        manifest.set_len(text.len() as u64)?;
        let mut scratch = Self {
            dir: dir.into(),
            _lock: lock,
            manifest,
            runs: Vec::new(),
            next_id: 0,
            spilled: table_len,
            merged: 0,
            disk: table_len,
            peak: table_len,
        };
        for line in text.lines().skip(1) {
            let (name, numbers) = line.split_once(' ').unwrap_or_default();
            let numbers: Vec<u64> = numbers
                .split(' ')
                .map(str::parse)
                .collect::<std::result::Result<_, _>>()
                .unwrap_or_default();
            let (run, replaces) = match (name, &numbers[..]) {
                ("run", &[id, start, end, bytes]) => ((id, start, end, bytes), None),
                ("merged", &[id, start, end, bytes, first, count]) => {
                    ((id, start, end, bytes), Some((first, count as usize)))
                }
                _ => return Err(Error::Invalid("unreadable build manifest")),
            };
            let (id, start, end, bytes) = run;
            scratch.apply(Run { id, files: start as u32..end as u32, bytes }, replaces)?;
        }
        let mut known: HashSet<_> =
            scratch.runs.iter().map(|run| scratch.run_path(run.id)).collect();
        let fixed = ["manifest", "files", "units", "checkpoint", "segment.part", "spool.part"];
        known.extend(fixed.map(|name| dir.join(name)));
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if !known.contains(&path) {
                fs::remove_file(path)?;
            }
        }
        Ok(scratch)
    }

    fn run_path(&self, id: u64) -> PathBuf {
        self.dir.join(format!("{id}.run"))
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id - 1
    }

    /// Takes a complete run into account. A merged run takes the place of
    /// the runs it was made from, given as the id of the first and their
    /// number; they are returned.
    fn apply(&mut self, run: Run, replaces: Option<(u64, usize)>) -> Result<Vec<Run>> {
        self.disk += run.bytes;
        self.peak = self.peak.max(self.disk);
        self.next_id = self.next_id.max(run.id + 1);
        let Some((first, count)) = replaces else {
            self.spilled += run.bytes;
            let at = self.runs.partition_point(|old| old.files.start <= run.files.start);
            // Runs that start at the same file hold pieces of it, oldest first.
            let before = self.runs[..at].last();
            assert!(before.is_none_or(|old| old.files.start < run.files.start || old.id < run.id));
            self.runs.insert(at, run);
            return Ok(Vec::new());
        };
        self.merged += run.bytes;
        let at = self.runs.iter().position(|old| old.id == first);
        let at = at.filter(|at| at + count <= self.runs.len());
        let at = at.ok_or(Error::Invalid("unreadable build manifest"))?;
        let replaced: Vec<Run> = self.runs.splice(at..at + count, [run]).collect();
        self.disk -= replaced.iter().map(|old| old.bytes).sum::<u64>();
        Ok(replaced)
    }

    /// Records the run written to `tmp` and deletes the runs it replaces.
    fn record(&mut self, run: Run, replaces: Option<(u64, usize)>, tmp: &Path) -> Result<()> {
        fs::rename(tmp, self.run_path(run.id))?;
        sync_dir(&self.dir)?;
        let Run { id, bytes, files: Range { start, end } } = run;
        let line = match replaces {
            None => format!("run {id} {start} {end} {bytes}\n"),
            Some((first, count)) => format!("merged {id} {start} {end} {bytes} {first} {count}\n"),
        };
        self.manifest.write_all(line.as_bytes())?;
        self.manifest.sync_data()?;
        for old in self.apply(run, replaces)? {
            fs::remove_file(self.run_path(old.id))?;
        }
        Ok(())
    }
}

/// A stretch of files not spilled yet, and whether a worker is on it.
struct Span {
    next: u32,
    end: u32,
    owned: bool,
}

struct Shared<'a> {
    scratch: &'a mut Scratch,
    spans: Vec<Span>,
}

impl Shared<'_> {
    /// Gives a worker the largest stretch nobody is on, or else the back
    /// half of the stretch with the most files left.
    /// Returns its index and first file.
    fn take_span(&mut self) -> Option<(usize, u32)> {
        let left = |span: &Span| span.end - span.next;
        let (at, span) = self.spans.iter_mut().enumerate().max_by_key(|(_, span)| left(span))?;
        if left(span) == 0 {
            return None;
        }
        if !span.owned {
            span.owned = true;
            return Some((at, span.next));
        }
        let back = Span { next: span.next + left(span) / 2, end: span.end, owned: true };
        span.end = back.next;
        let first = back.next;
        self.spans.push(back);
        Some((self.spans.len() - 1, first))
    }
}

/// One shingle thread: scans files and spills sorted runs.
struct Worker<'a> {
    inputs: &'a [(u64, PathBuf, Form)],
    /// By run key, whether the build covers the partition: for the grams of
    /// files, which in a chunked build are the g3 grams only, and of units.
    wanted: &'a [bool],
    unit_wanted: &'a [bool],
    /// The kinds of gram to buffer per file.
    caps: u32,
    options: &'a BuildOptions,
    /// Whether packed files get only some of their g4 grams.
    samples: bool,
    table: &'a File,
    plan: Option<&'a Plan>,
    shared: &'a Mutex<Shared<'a>>,
    /// Gram suffix and run-relative file id, bucketed by gram kind and prefix.
    pairs: [Vec<Vec<u32>>; 3],
    /// In a chunked build instead: gram suffix above, unit id below.
    unit_pairs: [Vec<Vec<u64>>; 3],
    unit_scratch: Vec<u64>,
    buffered: usize,
    /// Bucket lengths before the chunk being collected.
    lens: [Vec<usize>; 3],
    /// Gram suffixes of one partition seen in that chunk.
    seen: Vec<u64>,
    gram_scratch: Vec<u32>,
    data: Vec<u8>,
    first: u32,
    end: u32,
    /// Bytes of input behind `pairs`.
    input: u64,
}

impl Worker<'_> {
    fn run(&mut self) -> Result<()> {
        let mut span = None;
        loop {
            // The next file, or the next units that one file brings in.
            let units = self.plan.map_or(0, Plan::units);
            let ids = span.and_then(|span: usize| {
                let span = &mut self.shared.lock().unwrap().spans[span];
                (span.next < span.end).then(|| {
                    let first = span.next;
                    let end = match self.plan {
                        Some(plan) if first < units => plan.file_of(first).1.end,
                        _ => first + 1,
                    };
                    span.next = end.min(span.end);
                    first..span.next
                })
            });
            if let Some(ids) = ids {
                match self.plan {
                    Some(plan) if ids.start < units => self.add_units(plan, ids)?,
                    _ => self.add(ids.start, ids.start - units)?,
                }
                continue;
            }
            self.spill()?;
            let Some((taken, first)) = self.shared.lock().unwrap().take_span() else {
                return Ok(());
            };
            (span, self.first, self.end) = (Some(taken), first, first);
        }
    }

    /// Indexes the input `file` under `id`.
    fn add(&mut self, id: u32, file: u32) -> Result<()> {
        let row = ENTRY_LEN as u64 * u64::from(file);
        let (_, path, form) = &self.inputs[file as usize];
        let named = |e: io::Error| {
            io::Error::new(e.kind(), format!("{}: {e}", crate::input_name(path, *form)))
        };
        let changed = || named(io::Error::other("the file changed during the build"));
        // The chunks the plan has for the file, and the bytes read of the next.
        let mut chunks = self.plan.map_or(&[][..], |plan| plan.chunks(file)).iter().peekable();
        let mut unchecked = Vec::new();
        let mut file = crate::open_input(path, *form).map_err(named)?;
        let (mut hasher, mut size) = (Sha256::new(), 0u64);
        let mut data = std::mem::take(&mut self.data);
        data.clear();
        let mut packed = None;
        loop {
            // Keep the last 7 bytes, so that grams across the cut are seen.
            // The grams within them come up twice, as does every gram that
            // is in several chunks; spilling and merging drop the repeats.
            let kept = data.len().min(7);
            data.drain(..data.len() - kept);
            let read = (&mut file).take(CHUNK as u64).read_to_end(&mut data).map_err(named)?;
            hasher.update(&data[kept..]);
            size += read as u64;
            // The units of the file are listed for it as the plan has them.
            if let Some(plan) = self.plan {
                unchecked.extend_from_slice(&data[kept..]);
                let mut at = 0;
                while let Some(chunk) = chunks.next_if(|c| c.len as usize <= unchecked.len() - at) {
                    plan.check_chunk(path, chunk, &unchecked[at..at + chunk.len as usize])?;
                    at += chunk.len as usize;
                }
                unchecked.drain(..at);
            }
            self.collect_pairs(id, &data);
            if self.samples {
                self.sample_g4(id, &mut packed, read);
            }
            self.input += read as u64;
            let last = read < CHUNK;
            if last {
                let mut entry = [0; ENTRY_LEN];
                entry[..8].copy_from_slice(&size.to_le_bytes());
                entry[8..].copy_from_slice(&hasher.finalize_reset());
                if chunks.peek().is_some() || !unchecked.is_empty() {
                    return Err(changed().into());
                }
                self.table.write_all_at(&entry, row)?;
                self.end = id + 1;
            }
            // The input bound keeps runs coming, and so limits the work a
            // crash can lose, when a slice keeps few grams. Spill before the
            // next file id would overflow the packed pairs.
            let run_bytes = self.options.run_bytes;
            if self.buffered >= run_bytes
                || self.input / 8 >= run_bytes as u64
                || self.end - self.first >= RUN_FILE_LIMIT
            {
                self.spill()?;
            }
            if last {
                self.data = data;
                return Ok(());
            }
        }
    }

    /// Indexes the units `ids`, which one file brings in.
    fn add_units(&mut self, plan: &Plan, ids: Range<u32>) -> Result<()> {
        let (id, brought) = plan.file_of(ids.start);
        let (_, path, form) = &self.inputs[id as usize];
        let named = |e: io::Error| {
            io::Error::new(e.kind(), format!("{}: {e}", crate::input_name(path, *form)))
        };
        let changed = || named(io::Error::other("the file changed during the build"));
        let mut file = crate::open_input(path, *form).map_err(named)?;
        let side = plan.chunking.window as usize - 1;
        let mut data = std::mem::take(&mut self.data);
        data.clear();
        // The chunk in hand starts at `at`; `before` is the length of the last one.
        let (mut next, mut at, mut before) = (brought.start, 0, 0);
        for (nth, chunk) in plan.chunks(id).iter().enumerate() {
            if next >= ids.end {
                break;
            }
            let len = chunk.len as usize;
            if data.len() - at < len {
                // Keep what a seam takes of the chunk before.
                data.drain(..at - before.min(side));
                at = before.min(side);
                let more = (at + len - data.len()).max(CHUNK) as u64;
                (&mut file).take(more).read_to_end(&mut data).map_err(named)?;
                if data.len() - at < len {
                    return Err(changed().into());
                }
            }
            let end = at + len;
            // The grams of these bytes stand for every file the chunk is in.
            plan.check_chunk(path, chunk, &data[at..end])?;
            let seam = (nth > 0).then(|| plan.chunking.seam(&data[..end], before, at));
            for (unit, bytes) in [(chunk.unit, Some(&data[at..end])), (chunk.seam, seam)] {
                // A unit is new here if it takes the next id.
                if let Some(bytes) = bytes.filter(|_| unit == next) {
                    if ids.contains(&unit) {
                        self.collect_unit(unit, bytes);
                        self.end = unit + 1;
                    }
                    next += 1;
                }
            }
            (at, before) = (end, len);
            self.input += len as u64;
            let run_bytes = self.options.run_bytes;
            if self.buffered >= run_bytes || self.input / 8 >= run_bytes as u64 {
                self.spill()?;
            }
        }
        if next < ids.end {
            return Err(changed().into());
        }
        self.data = data;
        Ok(())
    }

    /// Buffers the g4 and w4 grams of one unit. Repeats within it are
    /// dropped when the buffer is spilled.
    fn collect_unit(&mut self, unit: u32, data: &[u8]) {
        let (wanted, pairs) = (self.unit_wanted, &mut self.unit_pairs);
        let mut count = 0;
        // Drops nearby repeats early, as for whole files.
        let mut recent = [[0; 1024]; 2];
        grams::scan_windows::<false>(data, |kind, gram| {
            if !wanted[key_of(kind, gram) as usize] {
                return;
            }
            if gram != 0 {
                let slot = (gram.wrapping_mul(0x9e37_79b9) >> 22) as usize;
                let last = &mut recent[kind as usize][slot];
                if *last == gram {
                    return;
                }
                *last = gram;
            }
            let suffix = gram & ((1 << (kind.key_bits() - PARTITION_BITS)) - 1);
            pairs[kind as usize][kind.partition(gram) as usize]
                .push(u64::from(suffix) << 32 | u64::from(unit));
            count += 1;
        });
        self.buffered += std::mem::size_of::<u64>() * count;
    }

    fn collect_pairs(&mut self, id: u32, data: &[u8]) {
        let g3_enabled = self.caps & Kind::G3.cap() != 0;
        let derived_g3 = g3_enabled && self.caps & Kind::G4.cap() != 0;
        let relative = id - self.first;
        debug_assert!(relative < RUN_FILE_LIMIT, "file id would overflow the packed pair");
        for (lens, buckets) in self.lens.iter_mut().zip(&self.pairs) {
            lens.clear();
            lens.extend(buckets.iter().map(Vec::len));
        }
        let pairs = &mut self.pairs;
        // A small cache drops nearby exact repeats early. A collision only
        // lets a repeat through to the bitmaps below.
        let mut recent_g4 = [0; 4096];
        let emit = |kind: Kind, gram: u32| {
            if !self.wanted[key_of(kind, gram) as usize] {
                return;
            }
            if kind == Kind::G4 && gram != 0 {
                let slot = (gram.wrapping_mul(0x9e37_79b9) >> 20) as usize;
                let last = &mut recent_g4[slot];
                if *last == gram {
                    return;
                }
                *last = gram;
            }
            pairs[kind as usize][kind.partition(gram) as usize].push(pair(kind, gram, relative));
        };
        if derived_g3 || !g3_enabled {
            grams::scan_windows::<false>(data, emit);
        } else {
            grams::scan(data, emit);
        }
        if derived_g3 {
            // Only the last three bytes of the chunk have no g4 to derive their g3 from.
            if let Some(&[a, b, c]) = data.last_chunk::<3>() {
                let gram = u32::from_be_bytes([0, a, b, c]);
                if self.wanted[key_of(Kind::G3, gram) as usize] {
                    let bucket = Kind::G3.partition(gram) as usize;
                    self.pairs[Kind::G3 as usize][bucket].push(pair(Kind::G3, gram, relative));
                }
            }
        }
        // Drop the repeats this chunk added to each bucket: a bitmap over the
        // gram suffixes of one partition stays in cache, where sorting a
        // whole chunk's grams would not.
        self.seen.resize(1 << (u32::BITS - PARTITION_BITS - 6), 0);
        let seen = &mut self.seen;
        for kind in Kind::ALL {
            let id_bits = u32::BITS - (kind.key_bits() - PARTITION_BITS);
            for prefix in 0..PARTITIONS {
                let from = self.lens[kind as usize][prefix];
                let bucket = &mut self.pairs[kind as usize][prefix];
                if bucket.len() == from {
                    continue;
                }
                let mut kept = from;
                for at in from..bucket.len() {
                    let pair = bucket[at];
                    let suffix = (pair >> id_bits) as usize;
                    let bit = 1 << (suffix % 64);
                    if seen[suffix / 64] & bit == 0 {
                        seen[suffix / 64] |= bit;
                        bucket[kept] = pair;
                        kept += 1;
                    }
                }
                bucket.truncate(kept);
                for &pair in &bucket[from..] {
                    seen[(pair >> id_bits) as usize / 64] = 0;
                }
                self.buffered += std::mem::size_of::<u32>() * (kept - from);
                if derived_g3 && kind == Kind::G4 {
                    // A g4 and its g3 prefix share a partition, and their pairs
                    // differ only in the g4's last byte. Repeats go below.
                    const _: () = assert!(Kind::G4.key_bits() - Kind::G3.key_bits() == 8);
                    let [g4, _, g3] = &mut self.pairs;
                    g3[prefix]
                        .extend(g4[prefix][from..].iter().map(|&pair| pair & !(0xff << id_bits)));
                }
            }
        }
    }

    /// Keeps only the sampled of the g4 grams just collected if the file is
    /// packed, which its first chunk decides.
    fn sample_g4(&mut self, id: u32, packed: &mut Option<bool>, read: usize) {
        let lens = &self.lens[Kind::G4 as usize];
        let buckets = &mut self.pairs[Kind::G4 as usize];
        let new = buckets.iter().zip(lens).map(|(bucket, len)| bucket.len() - len).sum();
        let first = packed.is_none();
        if !*packed.get_or_insert_with(|| grams::is_packed(read, || new)) {
            return;
        }
        let mut kept = 0;
        for (partition, (bucket, &from)) in (0..).zip(buckets.iter_mut().zip(lens)) {
            let mut end = from;
            for at in from..bucket.len() {
                let pair = bucket[at];
                if grams::is_sampled(
                    partition << (u32::BITS - PARTITION_BITS) | pair >> PARTITION_BITS,
                ) {
                    bucket[end] = pair;
                    end += 1;
                }
            }
            bucket.truncate(end);
            kept += end - from;
        }
        self.buffered -= std::mem::size_of::<u32>() * (new - kept);
        if first {
            let pair = pair(Kind::W4, grams::PACKED, id - self.first);
            self.pairs[Kind::W4 as usize][Kind::W4.partition(grams::PACKED) as usize].push(pair);
            self.buffered += std::mem::size_of::<u32>();
        }
    }

    /// Writes the buffered pairs as a run that completes the files `first..end`.
    fn spill(&mut self) -> Result<()> {
        if self.first == self.end && self.buffered == 0 {
            return Ok(());
        }
        let (id, tmp) = {
            let scratch = &mut self.shared.lock().unwrap().scratch;
            let id = scratch.new_id();
            (id, scratch.dir.join(format!("{id}.tmp")))
        };
        let mut run = RunWriter::create(&tmp, self.first)?;
        let mut ids = Vec::new();
        for (kind, buckets) in Kind::ALL.into_iter().zip(&mut self.unit_pairs) {
            let suffix_bits = kind.key_bits() - PARTITION_BITS;
            for (prefix, pairs) in buckets.iter_mut().enumerate() {
                let mut pairs = std::mem::take(pairs);
                // Units arrive in id order. Stable sorting by gram preserves it.
                let in_scratch = if pairs.len() < 512 {
                    pairs.sort_unstable();
                    false
                } else {
                    // Two passes of ten bits take in all of a gram's suffix.
                    const { assert!(Kind::G4.key_bits() - PARTITION_BITS <= 20) };
                    radix_sort::<2, 1024, _>(&mut pairs, &mut self.unit_scratch, u32::BITS)
                };
                let sorted = if in_scratch { &self.unit_scratch[..pairs.len()] } else { &pairs };
                for list in sorted.chunk_by(|a, b| a >> u32::BITS == b >> u32::BITS) {
                    let gram = (prefix as u32) << suffix_bits | (list[0] >> u32::BITS) as u32;
                    ids.clear();
                    ids.extend(list.iter().map(|&pair| pair as u32));
                    ids.dedup();
                    match ids[..] {
                        [id] => run.push_one(kind, gram, id)?,
                        _ => run.push(kind, gram, &ids)?,
                    }
                }
            }
        }
        for (kind, buckets) in Kind::ALL.into_iter().zip(&mut self.pairs) {
            let suffix_bits = kind.key_bits() - PARTITION_BITS;
            let id_bits = u32::BITS - suffix_bits;
            let mask = (1 << id_bits) - 1;
            for (prefix, pairs) in buckets.iter_mut().enumerate() {
                let mut pairs = std::mem::take(pairs);
                // Pairs arrive in file order. Stable sorting by gram preserves it.
                let in_scratch = if pairs.len() < 512 {
                    pairs.sort_unstable();
                    false
                } else if kind == Kind::G3 && pairs.len() >= 4096 {
                    radix_sort::<1, 4096, _>(&mut pairs, &mut self.gram_scratch, id_bits)
                } else {
                    radix_sort::<2, 1024, _>(&mut pairs, &mut self.gram_scratch, id_bits)
                };
                let sorted = if in_scratch { &self.gram_scratch[..pairs.len()] } else { &pairs };
                for list in sorted.chunk_by(|a, b| a >> id_bits == b >> id_bits) {
                    let gram = (prefix as u32) << suffix_bits | (list[0] >> id_bits);
                    if list.len() == 1 {
                        run.push_one(kind, gram, self.first + (list[0] & mask))?;
                    } else {
                        ids.clear();
                        ids.extend(list.iter().map(|&pair| self.first + (pair & mask)));
                        ids.dedup();
                        run.push(kind, gram, &ids)?;
                    }
                }
            }
        }
        let bytes = run.finish(keys(self.options).map(|(_, key)| key))?;
        let run = Run { id, files: self.first..self.end, bytes };
        self.table.sync_data()?;
        self.shared.lock().unwrap().scratch.record(run, None, &tmp)?;
        (self.first, self.input, self.buffered) = (self.end, 0, 0);
        Ok(())
    }
}

/// A buffered pair: the gram bits below its partition, then the run-relative file id.
fn pair(kind: Kind, gram: u32, relative: u32) -> u32 {
    let suffix_bits = kind.key_bits() - PARTITION_BITS;
    (gram & ((1 << suffix_bits) - 1)) << (u32::BITS - suffix_bits) | relative
}

/// Spills every file, and every unit of the `plan`, that no run covers yet.
fn shingle(
    scratch: &mut Scratch,
    table: &File,
    inputs: &[(u64, PathBuf, Form)],
    plan: Option<&Plan>,
    options: &BuildOptions,
) -> Result<()> {
    let mut spans = Vec::new();
    let mut next = 0;
    let covered = scratch.runs.iter().map(|run| (run.files.start, run.files.end));
    let units = plan.map_or(0, Plan::units);
    for (start, end) in covered.chain([(units + inputs.len() as u32, 0)]) {
        // No stretch holds both units and files: they are buffered differently.
        for (next, end) in [(next, start.min(units)), (next.max(units), start)] {
            if next < end {
                spans.push(Span { next, end, owned: false });
            }
        }
        next = next.max(end);
    }
    let (mut wanted, mut unit_wanted) = (vec![false; 3 * PARTITIONS], vec![false; 3 * PARTITIONS]);
    let caps = options.caps & plan.map_or(CAP_ALL, |_| Kind::G3.cap());
    for (kind, key) in keys(options) {
        wanted[key as usize] = caps & kind.cap() != 0;
        unit_wanted[key as usize] = kind.lists_units();
    }
    let (wanted, unit_wanted) = (&wanted[..], &unit_wanted[..]);
    let shared = &Mutex::new(Shared { scratch, spans });
    std::thread::scope(|scope| {
        let work = || {
            let pairs = std::array::from_fn(|_| vec![Vec::new(); PARTITIONS]);
            let buckets = if plan.is_some() { PARTITIONS } else { 0 };
            let unit_pairs = std::array::from_fn(|_| vec![Vec::new(); buckets]);
            let (buffered, lens, seen, data, first, end, input) = Default::default();
            let mut worker = Worker {
                inputs,
                wanted,
                unit_wanted,
                caps,
                options,
                samples: plan.is_none()
                    && options.slice.is_none()
                    && options.caps | CAP_SIZE == CAP_ALL,
                table,
                plan,
                shared,
                pairs,
                unit_pairs,
                unit_scratch: Vec::new(),
                buffered,
                lens,
                seen,
                gram_scratch: Vec::new(),
                data,
                first,
                end,
                input,
            };
            let result = worker.run();
            if result.is_err() {
                // Let the other workers spill what they have and stop.
                shared.lock().unwrap().spans.iter_mut().for_each(|span| span.next = span.end);
            }
            result
        };
        let workers: Vec<_> = (0..options.workers).map(|_| scope.spawn(work)).collect();
        workers.into_iter().try_for_each(|worker| worker.join().unwrap())
    })
}

/// The partitions a build covers, as run keys in merge order.
fn keys(options: &BuildOptions) -> impl Iterator<Item = (Kind, u32)> + '_ {
    let kinds = Kind::ALL.into_iter().filter(|kind| options.caps & kind.cap() != 0);
    kinds.flat_map(move |kind| {
        let partitions = (0..PARTITIONS as u32)
            .filter(|&partition| options.slice.is_none_or(|slice| slice.has_partition(partition)));
        partitions.map(move |partition| (kind, key(kind, partition)))
    })
}

const TRIGRAM_MERGE_WORDS: usize = 4;

/// Reads several runs, in file order, as one.
struct Merger {
    readers: Vec<RunReader>,
    unpack: Unpacker,
    /// Branchless direct-entry loser tree reused across partitions.
    active: Vec<usize>,
    tree: Vec<u64>,
    winners: Vec<u64>,
    ids: Vec<u32>,
    pending: Vec<[u64; TRIGRAM_MERGE_WORDS]>,
}

impl Merger {
    fn new(files: &[Arc<File>], runs: &[Run]) -> Result<Self> {
        let readers =
            files.iter().zip(runs).map(|(file, run)| RunReader::new(file.clone(), run.files.start));
        Ok(Self {
            readers: readers.collect(),
            unpack: Unpacker::new()?,
            active: Vec::new(),
            tree: Vec::new(),
            winners: Vec::new(),
            ids: Vec::new(),
            pending: Vec::new(),
        })
    }

    /// A g3 partition has only 4096 possible grams. Track the next gram of
    /// each run in a bitmap and visit equal grams in run order.
    fn trigram_partition(
        &mut self,
        key: u32,
        mut sink: impl FnMut(u32, &[u32]) -> Result<()>,
    ) -> Result<()> {
        const SUFFIX_BITS: u32 = Kind::G3.key_bits() - PARTITION_BITS;
        const GRAMS_PER_PARTITION: usize = 1 << SUFFIX_BITS;
        let first = (key & (PARTITIONS as u32 - 1)) << SUFFIX_BITS;
        self.pending.resize(GRAMS_PER_PARTITION, [0; TRIGRAM_MERGE_WORDS]);
        let enqueue = |pending: &mut [[u64; TRIGRAM_MERGE_WORDS]], gram: u32, slot: usize| {
            let row = gram
                .checked_sub(first)
                .and_then(|at| pending.get_mut(at as usize))
                .ok_or(Error::Invalid("gram outside its run partition"))?;
            row[slot / 64] |= 1 << (slot % 64);
            Ok::<(), Error>(())
        };
        for (slot, &entry) in self.winners.iter().take(self.active.len()).enumerate() {
            enqueue(&mut self.pending, (entry >> 32) as u32, slot)?;
        }
        let words = self.active.len().div_ceil(64);
        for at in 0..GRAMS_PER_PARTITION {
            let gram = first + at as u32;
            self.ids.clear();
            for word in 0..words {
                let mut pending = std::mem::take(&mut self.pending[at][word]);
                while pending != 0 {
                    let slot = word * 64 + pending.trailing_zeros() as usize;
                    pending &= pending - 1;
                    let reader = &mut self.readers[self.active[slot]];
                    let had = self.ids.len();
                    reader.ids(&mut self.unpack, &mut self.ids)?;
                    if had > 0 && self.ids[had] <= self.ids[had - 1] {
                        if self.ids[had] < self.ids[had - 1] {
                            return Err(Error::Invalid("runs overlap"));
                        }
                        self.ids.remove(had);
                    }
                    if let Some(next) = reader.next_gram(&mut self.unpack)? {
                        if next <= gram {
                            return Err(Error::Invalid("grams out of order in run"));
                        }
                        enqueue(&mut self.pending, next, slot)?;
                    }
                }
            }
            if !self.ids.is_empty() {
                sink(gram, &self.ids)?;
            }
        }
        Ok(())
    }

    /// Passes every gram of one partition to `sink` with its whole posting list.
    fn partition(
        &mut self,
        key: u32,
        mut sink: impl FnMut(u32, &[u32]) -> Result<()>,
    ) -> Result<()> {
        self.active.clear();
        let mut first_entry = 0u64;
        for (at, reader) in self.readers.iter_mut().enumerate() {
            reader.enter(key)?;
            if let Some(gram) = reader.next_gram(&mut self.unpack)? {
                let slot = self.active.len();
                let entry = u64::from(gram) << 32 | slot as u64;
                if slot == 0 {
                    first_entry = entry;
                } else {
                    if slot == 1 {
                        self.winners.clear();
                        self.winners.push(first_entry);
                    }
                    self.winners.push(entry);
                }
                self.active.push(at);
            }
        }
        let k = self.active.len();
        if k == 0 {
            return Ok(());
        }
        if k == 1 {
            let reader = &mut self.readers[self.active[0]];
            let mut gram = (first_entry >> 32) as u32;
            loop {
                if reader.count() == 1 {
                    let id0 = reader.single_id(&mut self.unpack)?;
                    sink(gram, &[id0])?;
                } else {
                    self.ids.clear();
                    reader.ids(&mut self.unpack, &mut self.ids)?;
                    sink(gram, &self.ids)?;
                }
                let Some(next) = reader.next_gram(&mut self.unpack)? else {
                    return Ok(());
                };
                gram = next;
            }
        }
        // Small merges cost less than walking every trigram in the partition.
        if key >> PARTITION_BITS == Kind::G3 as u32 && (8..=64 * TRIGRAM_MERGE_WORDS).contains(&k) {
            return self.trigram_partition(key, sink);
        }
        let k_pow2 = k.next_power_of_two();
        self.tree.resize(k_pow2, u64::MAX);
        self.winners.resize(2 * k_pow2, u64::MAX);
        // Move the `k` initial entries to the leaves `k_pow2..k_pow2 + k`.
        self.winners.copy_within(0..k, k_pow2);
        self.winners[k_pow2 + k..2 * k_pow2].fill(u64::MAX);
        let tree = &mut self.tree[..k_pow2];
        for node in (1..k_pow2).rev() {
            let left = self.winners[2 * node];
            let right = self.winners[2 * node + 1];
            self.winners[node] = left.min(right);
            tree[node] = left.max(right);
        }
        #[inline(always)]
        fn step(tree: &mut [u64], idx: usize, w_key: u64) -> u64 {
            let challenger = tree[idx];
            tree[idx] = challenger.max(w_key);
            challenger.min(w_key)
        }
        #[inline(always)]
        fn advance(
            reader: &mut RunReader,
            unpack: &mut Unpacker,
            tree: &mut [u64],
            k_pow2: usize,
            slot: usize,
        ) -> io::Result<u64> {
            let mut w_key = match reader.next_gram(unpack)? {
                Some(next) => u64::from(next) << 32 | slot as u64,
                None => u64::MAX,
            };
            let mut idx = (k_pow2 + slot) >> 1;
            while idx > 0 {
                w_key = step(tree, idx, w_key);
                idx >>= 1;
            }
            Ok(w_key)
        }
        let mut w_key = self.winners[1];
        while w_key != u64::MAX {
            let gram = (w_key >> 32) as u32;
            let slot = (w_key as u32) as usize;
            let reader = &mut self.readers[self.active[slot]];
            if reader.count() == 1 {
                let id0 = reader.single_id(&mut self.unpack)?;
                w_key = advance(reader, &mut self.unpack, tree, k_pow2, slot)?;
                if w_key == u64::MAX || (w_key >> 32) as u32 != gram {
                    sink(gram, &[id0])?;
                    continue;
                }
                self.ids.clear();
                self.ids.push(id0);
            } else {
                self.ids.clear();
                reader.ids(&mut self.unpack, &mut self.ids)?;
                w_key = advance(reader, &mut self.unpack, tree, k_pow2, slot)?;
                if w_key == u64::MAX || (w_key >> 32) as u32 != gram {
                    sink(gram, &self.ids)?;
                    continue;
                }
            }
            loop {
                let slot = (w_key as u32) as usize;
                let reader = &mut self.readers[self.active[slot]];
                let had = self.ids.len();
                reader.ids(&mut self.unpack, &mut self.ids)?;
                // A file cut across two runs is in both.
                if self.ids[had] <= self.ids[had - 1] {
                    if self.ids[had] < self.ids[had - 1] {
                        return Err(Error::Invalid("runs overlap"));
                    }
                    self.ids.remove(had);
                }
                w_key = advance(reader, &mut self.unpack, tree, k_pow2, slot)?;
                if w_key == u64::MAX || (w_key >> 32) as u32 != gram {
                    break;
                }
            }
            sink(gram, &self.ids)?;
        }
        Ok(())
    }

    /// Moves every reader to `starts` and encodes the partition `key` there,
    /// which must end at `ends`. The ids in the runs are `first` too high.
    fn encode(
        &mut self,
        key: u32,
        encoded: &mut Partition,
        first: u32,
        starts: &[u64],
        ends: &[u64],
    ) -> Result<()> {
        for ((reader, &start), &end) in self.readers.iter_mut().zip(starts).zip(ends) {
            reader.seek(start, Some(end))?;
        }
        let mut lowered = Vec::new();
        self.partition(key, |gram, ids| {
            if first == 0 {
                return encoded.push_ascending(gram, ids);
            }
            lowered.clear();
            for &id in ids {
                lowered.push(
                    id.checked_sub(first).ok_or(Error::Invalid("a unit in a list of files"))?,
                );
            }
            encoded.push_ascending(gram, &lowered)
        })?;
        if self.readers.iter().map(|reader| reader.offset).ne(ends.iter().copied()) {
            return Err(Error::Invalid("runs end a partition where their headers do not"));
        }
        Ok(())
    }
}

fn open_runs(scratch: &Scratch, runs: &[Run]) -> io::Result<Vec<Arc<File>>> {
    runs.iter().map(|run| Ok(Arc::new(File::open(scratch.run_path(run.id))?))).collect()
}

/// Merges the cheapest stretch of neighbouring runs into one, enough of
/// them to get down to `fan_in` runs in as few passes as possible.
fn merge_pass(scratch: &mut Scratch, options: &BuildOptions) -> Result<()> {
    let count = options.fan_in.min(scratch.runs.len() - options.fan_in + 1);
    let cost = |runs: &[Run]| runs.iter().map(|run| run.bytes).sum::<u64>();
    let (at, _) =
        scratch.runs.windows(count).enumerate().min_by_key(|(_, runs)| cost(runs)).unwrap();
    let runs = &scratch.runs[at..at + count];
    let files = runs[0].files.start..runs[count - 1].files.end;
    let mut merger = Merger::new(&open_runs(scratch, runs)?, runs)?;
    for reader in &mut merger.readers {
        reader.seek(0, None)?;
    }
    let replaces = Some((runs[0].id, count));
    let id = scratch.new_id();
    let tmp = scratch.dir.join(format!("{id}.tmp"));
    let mut run = RunWriter::create(&tmp, files.start)?;
    for (kind, key) in keys(options) {
        merger.partition(key, |gram, ids| Ok(run.push(kind, gram, ids)?))?;
    }
    // A frame keyed past the build's partitions would never be read.
    if !merger.readers.iter().all(|reader| reader.at_end()) {
        return Err(Error::Invalid("a run has frames the build does not cover"));
    }
    let bytes = run.finish(keys(options).map(|(_, key)| key))?;
    scratch.record(Run { id, files, bytes }, replaces, &tmp)
}

/// What the final merge saves: where to carry on, and the writer's state.
struct Checkpoint {
    /// The next key to merge.
    key: u64,
    /// Peak disk use so far.
    peak: u64,
    /// How far each run has been read.
    offsets: Vec<u64>,
    writer: Vec<u8>,
}

impl Checkpoint {
    /// On disk: key, peak, run count, then id and offset per run, as u64;
    /// the writer's state; a crc32c of all that.
    fn read(scratch: &Scratch) -> Result<Option<Self>> {
        let saved = match fs::read(scratch.dir.join("checkpoint")) {
            Ok(saved) => saved,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let bad = Error::Invalid("checkpoint is damaged or of other runs");
        let Some((body, crc)) = saved.split_last_chunk::<4>() else {
            return Err(bad);
        };
        let mut words =
            body.chunks_exact(8).map(|word| u64::from_le_bytes(word.try_into().unwrap()));
        let mut word = || words.next().unwrap_or(u64::MAX);
        let (key, peak, count) = (word(), word(), word());
        let mut offsets = Vec::new();
        for run in &scratch.runs {
            if word() != run.id {
                return Err(bad);
            }
            offsets.push(word());
        }
        if crc32c::crc32c(body) != u32::from_le_bytes(*crc) || count != offsets.len() as u64 {
            return Err(bad);
        }
        let writer = body.get(8 * (3 + 2 * offsets.len())..).ok_or(bad)?.into();
        Ok(Some(Self { key, peak, offsets, writer }))
    }

    fn write(&self, scratch: &Scratch) -> io::Result<()> {
        let mut words = vec![self.key, self.peak, self.offsets.len() as u64];
        words.extend(
            scratch.runs.iter().zip(&self.offsets).flat_map(|(run, &offset)| [run.id, offset]),
        );
        let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        bytes.extend(&self.writer);
        bytes.extend(crc32c::crc32c(&bytes).to_le_bytes());
        write_atomic(&scratch.dir.join("checkpoint"), &bytes)
    }
}

/// A partition to encode, by its place in the merge, and where it goes.
type Job = (usize, SyncSender<Partition>);

/// A guess at the memory an encoded partition takes for each byte it takes
/// in the runs: it comes out at about 1.6 times as large, in vectors that
/// may be up to half empty.
const ENCODED_PER_RUN_BYTE: u64 = 4;

/// Merges all runs into the segment and publishes it.
///
/// Workers merge and encode whole partitions; this thread hands them out
/// and appends what comes back in partition order. At most 16 partitions
/// per worker are in flight, and beyond the one appended next only as many
/// as are thought to fit in half of what the workers' buffers took while
/// scanning. Checkpoints fall between partitions.
fn final_merge(
    scratch: &mut Scratch,
    saved: Option<Checkpoint>,
    segment: &Path,
    files: impl ExactSizeIterator<Item = FileEntry>,
    plan: Option<&Plan>,
    options: &BuildOptions,
) -> Result<()> {
    let count = scratch.runs.len();
    let (mut state, mut writer, mut saved) = match saved {
        Some(state) => {
            let writer = SegmentWriter::resume(&scratch.dir, segment, &state.writer)?;
            let written = writer.written();
            (state, writer, Some(written))
        }
        // Not saved yet: the first checkpoint is taken before anything is merged.
        None => {
            let BuildOptions { caps, slice, .. } = *options;
            let mut writer =
                SegmentWriter::create_in(&scratch.dir, segment, caps, slice, files.len() as u32)?;
            if let Some(plan) = plan {
                writer = writer.chunked(plan.units())?;
            }
            (
                Checkpoint { key: 0, peak: 0, offsets: vec![0; count], writer: Vec::new() },
                writer,
                None,
            )
        }
    };
    let resume_at = state.key;
    let all_keys: Vec<_> = keys(options).collect();
    let first = all_keys.partition_point(|&(_, key)| u64::from(key) < resume_at);
    let keys = &all_keys[first..];
    // One descriptor per run, shared by the workers.
    let run_files = open_runs(scratch, &scratch.runs)?;
    // Where each partition starts in each run, and where the runs end:
    // `count` offsets per partition, and as many after the last.
    let mut starts = vec![0; (keys.len() + 1) * count];
    for (at, (file, run)) in run_files.iter().zip(&scratch.runs).enumerate() {
        let run_starts = run::partition_starts(file, run.bytes, all_keys.len())?;
        starts
            .iter_mut()
            .skip(at)
            .step_by(count)
            .zip(run_starts.into_iter().skip(first))
            .for_each(|(to, start)| *to = start);
    }
    let starts = |at: usize| &starts[at * count..(at + 1) * count];
    if saved.is_some() && starts(0) != state.offsets {
        return Err(Error::Invalid("checkpoint offsets do not match the runs"));
    }
    let mergers: Vec<_> = (0..options.workers)
        .map(|_| Merger::new(&run_files, &scratch.runs))
        .collect::<Result<_>>()?;
    let mut freed = vec![0; count];
    let mut free = |scratch: &mut Scratch, offsets: &[u64]| {
        for (at, &offset) in offsets.iter().enumerate() {
            let path = scratch.run_path(scratch.runs[at].id);
            if offset - freed[at] >= FREE_BYTES && free_prefix(&path, freed[at], offset) {
                scratch.disk -= offset - freed[at];
                freed[at] = offset;
            }
        }
    };
    scratch.peak = scratch.peak.max(state.peak);
    free(scratch, starts(0));

    // What the ids in the lists of a kind are below, and the id in the runs
    // of the first of them: files come after the units of a chunked build.
    let file_count = files.len() as u64;
    let universe = |kind: Kind| match plan {
        Some(plan) if kind.lists_units() => (u64::from(plan.units()), 0),
        Some(plan) => (file_count, plan.units()),
        None => (file_count, 0),
    };
    // What a partition will take in memory once encoded, judged by its size
    // in the runs, and how much may be in flight at once.
    let cost = |at: usize| {
        ENCODED_PER_RUN_BYTE
            * starts(at + 1).iter().zip(starts(at)).map(|(end, start)| end - start).sum::<u64>()
    };
    let (window, budget) = (16 * options.workers, (options.workers * options.run_bytes / 2) as u64);
    let (jobs, queue) = mpsc::sync_channel::<Job>(window);
    let pool = &Mutex::new((0..window).map(|_| Partition::new(file_count)).collect::<Vec<_>>());
    let queue = &Mutex::new(queue);
    // Set on the first failure, which goes in `failure`, and when the
    // merge ends: workers then take no further partitions.
    let (stop, failure) = (&AtomicBool::new(false), &Mutex::new(None));
    std::thread::scope(|scope| {
        for mut merger in mergers {
            scope.spawn(move || loop {
                // The lock must go before the work starts.
                let job = queue.lock().unwrap().recv();
                let Ok((at, done)) = job else {
                    return;
                };
                if stop.load(Ordering::Acquire) {
                    return;
                }
                let mut encoded =
                    pool.lock().unwrap().pop().unwrap_or_else(|| Partition::new(file_count));
                let (kind, key) = keys[at];
                let (universe, first) = universe(kind);
                encoded.reset(universe);
                match merger.encode(key, &mut encoded, first, starts(at), starts(at + 1)) {
                    Ok(()) => drop(done.send(encoded)),
                    Err(error) => {
                        failure.lock().unwrap().get_or_insert(error);
                        stop.store(true, Ordering::Release);
                        return;
                    }
                }
            });
        }
        let append = || -> Result<()> {
            let (jobs, mut pending, mut next, mut in_flight) = (jobs, VecDeque::new(), 0, 0);
            for (at, &(kind, key)) in keys.iter().enumerate() {
                // Always the partition to append next, and those after it
                // as far as the window and the budget allow.
                while next < keys.len()
                    && pending.len() < window
                    && (pending.is_empty() || in_flight + cost(next) <= budget)
                {
                    let (done, encoded) = mpsc::sync_channel(1);
                    jobs.send((next, done)).unwrap();
                    pending.push_back((encoded, cost(next)));
                    in_flight += cost(next);
                    next += 1;
                }
                let written = writer.written();
                if saved.is_none_or(|saved| written - saved >= CHECKPOINT_BYTES) {
                    saved = Some(written);
                    scratch.peak = scratch.peak.max(scratch.disk + written);
                    state = Checkpoint {
                        key: u64::from(key),
                        peak: scratch.peak,
                        offsets: starts(at).into(),
                        writer: writer.checkpoint()?,
                    };
                    state.write(scratch)?;
                    free(scratch, starts(at));
                }
                let (encoded, cost) = pending.pop_front().unwrap();
                let Ok(mut encoded) = encoded.recv() else {
                    // Its worker failed, or stopped for another that did.
                    let failed = failure.lock().unwrap().take();
                    return Err(failed.unwrap_or(Error::Invalid("a merge worker panicked")));
                };
                in_flight -= cost;
                writer.push_partition(kind, &mut encoded)?;
                // Large buffers are not kept: together they would outgrow the budget.
                if cost <= budget / window as u64 {
                    pool.lock().unwrap().push(encoded);
                }
            }
            Ok(())
        };
        let result = append();
        stop.store(true, Ordering::Release);
        result
    })?;
    match plan {
        Some(plan) => writer.finish_chunked(files, &plan.table()),
        None => writer.finish(files),
    }
}

/// The rows of the segment's file table: the inputs' ids beside the sizes
/// and hashes the build recorded.
fn entries<'a>(
    inputs: &'a [(u64, PathBuf, Form)],
    table: &'a [u8],
) -> impl ExactSizeIterator<Item = FileEntry> + 'a {
    inputs.iter().zip(table.chunks_exact(ENTRY_LEN)).map(|(input, row)| FileEntry {
        catalog_id: input.0,
        size: u64::from_le_bytes(row[..8].try_into().unwrap()),
        sha256: row[8..].try_into().unwrap(),
    })
}

/// What the build fingerprint holds of an input file. A pack grows, but the
/// range of one of its samples never changes. Other inputs keep the text
/// they had before packs, so a build begun by an older ursadb carries on.
fn fingerprint_of(stat: &fs::Metadata, form: Form) -> io::Result<String> {
    Ok(match form {
        Form::Pack { .. } => format!("\0{form:?}\n"),
        _ => format!("\0{} {:?} {}\n", stat.len(), stat.modified()?, form == Form::Zstd),
    })
}

/// Builds the segment at `segment` from `inputs`: catalog id, path, and
/// how the file keeps its content (see [`crate::open_input`]). A
/// file's id in the segment is its position in the list.
///
/// The build works in a directory of its own that it creates inside
/// `scratch`, which must be on the segment's filesystem and have room for
/// about the size of the segment. If the build is interrupted, calling this
/// again with the same segment path, unchanged inputs, capabilities, slice
/// and fan-in carries on from what that directory holds. The segment appears
/// at its path only when it is complete, and the directory is removed
/// afterwards, its manifest last; nothing else in `scratch` is touched. A
/// segment found at its path counts as published by an interrupted build
/// if it has the capabilities, the slice and, row for row, the files the
/// build recorded in that directory, or, where the directory is empty or
/// gone, the files read again; then the call only tidies up. Any other
/// segment is refused and the directory is kept.
pub fn build(
    segment: &Path,
    scratch: &Path,
    inputs: &[(u64, PathBuf, Form)],
    options: &BuildOptions,
) -> Result<BuildStats> {
    if options.workers == 0 || options.fan_in < 2 {
        return Err(Error::Invalid("a build needs a worker and a fan-in of at least 2"));
    }
    if u32::try_from(inputs.len()).is_err() {
        return Err(Error::Invalid("too many files for one segment"));
    }
    if options.caps & !CAP_ALL != 0 {
        return Err(Error::UnknownCapabilities(options.caps & !CAP_ALL));
    }
    let name = segment.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut dir = OsString::from("s2-build-");
    dir.push(name);
    let dir = scratch.join(dir);
    // A segment that is there may be ours, published by a build that was
    // stopped before, while or after tidying up; tidying up leaves the
    // manifest to the end, and then an empty directory. With the manifest,
    // that is checked below.
    let published = entry_exists(segment)?;
    if published && !dir.join("manifest").try_exists()? {
        let emptied = match fs::read_dir(&dir) {
            Ok(mut entries) => entries.next().is_none(),
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        };
        let found = Segment::open(segment).ok();
        let same = match &found {
            Some(found) if emptied => ours(found, inputs, options, None)?,
            _ => false,
        };
        if !same {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        // Another rerun may be tidying up too: gone is as good as removed.
        if entry_exists(&dir)? {
            let tidy = || -> Result<()> {
                let _lock = lock_dir(&dir)?;
                fs::remove_dir(&dir)?;
                Ok(sync_dir(beside(&dir))?)
            };
            match tidy() {
                Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {}
                result => result?,
            }
        }
        let segment = found.map_or(0, |found| found.byte_len() as u64);
        return Ok(BuildStats { segment, spilled: 0, merged: 0, output: 0, peak_scratch: 0 });
    }
    // Sizes and modification times are in, so that a file changed while the
    // build was down is not mixed with what was read of it before.
    let mut hasher = Sha256::new();
    let BuildOptions { caps, slice, fan_in, chunking, .. } = options;
    hasher.update(format!("{caps} {slice:?} {fan_in} {}\n", inputs.len()));
    if let Some(chunking) = chunking {
        chunking.checked()?;
        hasher.update(format!("{chunking:?}\n"));
    }
    for (catalog_id, path, form) in inputs {
        let named = |e: io::Error| {
            io::Error::new(e.kind(), format!("{}: {e}", crate::input_name(path, *form)))
        };
        let stat = fs::metadata(path).map_err(named)?;
        hasher.update(catalog_id.to_le_bytes());
        hasher.update(path.as_os_str().as_encoded_bytes());
        hasher.update(fingerprint_of(&stat, *form)?);
    }
    let fingerprint: String = hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    let table_len = (ENTRY_LEN * inputs.len()) as u64;
    // The segment is published by hard link from the scratch directory.
    fs::create_dir_all(scratch)?;
    if fs::metadata(scratch)?.dev() != fs::metadata(beside(segment))?.dev() {
        return Err(Error::Invalid("scratch directory is not on the segment's filesystem"));
    }
    let mut scratch = Scratch::open(&dir, &fingerprint, table_len)?;
    let table_path = scratch.dir.join("files");
    let had_table = table_path.try_exists()?;
    let table = OpenOptions::new().write(true).create(true).truncate(false).open(&table_path)?;
    table.set_len(table_len)?;

    if published {
        // Ours only if it holds what this build writes; the table is complete
        // once a segment was published from it, and read again if tidying up
        // got as far as removing it.
        let table = if had_table { Some(fs::read(&table_path)?) } else { None };
        let same = match Segment::open(segment) {
            Ok(found) => ours(&found, inputs, options, table.as_deref())?,
            Err(_) => false,
        };
        if !same {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        // The link may be newer than the last sync of its directory.
        sync_dir(beside(segment))?;
    } else {
        // No run is spilled before the plan is saved.
        let plan_path = scratch.dir.join("units");
        let plan = match chunking {
            Some(chunking) => match Plan::load(&plan_path, inputs.len(), *chunking)? {
                Some(plan) => Some(plan),
                None => {
                    let plan = Plan::make(inputs, *chunking, options.workers, options.run_bytes)?;
                    // Units and files share the ids of the runs.
                    if plan.units().checked_add(inputs.len() as u32).is_none() {
                        return Err(Error::Invalid("too many units for one segment"));
                    }
                    plan.save(&plan_path)?;
                    Some(plan)
                }
            },
            None => None,
        };
        let plan = plan.as_ref();
        shingle(&mut scratch, &table, inputs, plan, options)?;
        // Once the final merge has started, the runs stay as they are.
        let saved = Checkpoint::read(&scratch)?;
        while saved.is_none() && scratch.runs.len() > options.fan_in {
            merge_pass(&mut scratch, options)?;
        }
        let table = fs::read(&table_path)?;
        final_merge(&mut scratch, saved, segment, entries(inputs, &table), plan, options)?;
    }
    let opened = Segment::open(segment)?;
    let segment = opened.byte_len() as u64;
    // Directories and sizes are spooled first and then copied into place.
    let len = |id: usize| opened.sections()[id].map_or(0, |section| section.len as u64);
    let directories: u64 = Kind::ALL.iter().map(|kind| len(kind.directory_section())).sum();
    let output = segment + directories + len(SECTION_SIZES);
    if !published {
        scratch.peak = scratch.peak.max(scratch.disk + output);
    }
    // Still locked, so that no other build gets in while it goes.
    remove_scratch(&scratch.dir)?;
    let Scratch { spilled, merged, peak, .. } = scratch;
    Ok(BuildStats { segment, spilled, merged, output, peak_scratch: peak })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merger_seeks_past_a_freed_run_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run");
        let gram = 1 << (Kind::G4.key_bits() - crate::PARTITION_BITS);
        let mut writer = RunWriter::create(&path, 0).unwrap();
        writer.push(Kind::G4, 0, &[0]).unwrap();
        writer.push(Kind::G4, gram, &[0]).unwrap();
        let bytes = writer.finish(0..2).unwrap();
        let file = Arc::new(OpenOptions::new().read(true).write(true).open(path).unwrap());
        let starts = run::partition_starts(&file, bytes, 2).unwrap();
        file.write_all_at(&vec![0; starts[1] as usize], 0).unwrap();

        let runs = [Run { id: 0, files: 0..1, bytes }];
        let mut merger = Merger::new(&[file], &runs).unwrap();
        let mut part = Partition::new(1);
        merger.encode(1, &mut part, 0, &starts[1..2], &starts[2..]).unwrap();
    }

    #[test]
    fn whole_files_keep_their_fingerprint_text() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let stat = file.as_file().metadata().unwrap();
        let old =
            |stored: bool| format!("\0{} {:?} {stored}\n", stat.len(), stat.modified().unwrap());
        assert_eq!(fingerprint_of(&stat, Form::Raw).unwrap(), old(false));
        assert_eq!(fingerprint_of(&stat, Form::Zstd).unwrap(), old(true));
    }

    fn write_inputs(dir: &Path, files: &[Vec<u8>]) -> Vec<(u64, PathBuf, Form)> {
        let write = |(i, data)| {
            let path = dir.join(format!("file{i}"));
            fs::write(&path, data).unwrap();
            (i as u64, path, Form::Raw)
        };
        files.iter().enumerate().map(write).collect()
    }

    fn reference(dir: &Path, files: &[Vec<u8>], chunking: Chunking) -> Vec<u8> {
        let path = dir.join("reference");
        let mut builder = crate::Builder::chunked(CAP_ALL, None, chunking).unwrap();
        for (i, data) in files.iter().enumerate() {
            builder.add(i as u64, data).unwrap();
        }
        builder.finish(&path).unwrap();
        fs::read(path).unwrap()
    }

    thread_local! {
        pub(super) static STORED_OPENS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Comparing chunks in other files and in reverse order takes one pass per sample.
    #[test]
    fn stored_comparisons_read_each_sample_once() {
        let dir = tempfile::tempdir().unwrap();
        let chunking = Chunking::new(8, 8, 8, 8).unwrap();
        let files = [
            b"aaaaaaaaBBBBBBBB".to_vec(),
            b"ccccccccDDDDDDDD".to_vec(),
            b"BBBBBBBBDDDDDDDDaaaaaaaacccccccc".to_vec(),
        ];
        let mut inputs = write_inputs(dir.path(), &files);
        for ((_, path, form), data) in inputs.iter_mut().zip(&files) {
            let mut encoder = zstd::Encoder::new(File::create(path).unwrap(), 1).unwrap();
            encoder.include_checksum(true).unwrap();
            encoder.write_all(data).unwrap();
            encoder.finish().unwrap();
            *form = Form::Zstd;
        }
        let expected = reference(dir.path(), &files, chunking);
        // With room for only the first file, the second is opened twice.
        for (run_bytes, opens) in [(32, 3), (16, 4)] {
            let path = dir.path().join(format!("segment-{run_bytes}"));
            let options =
                BuildOptions { chunking: Some(chunking), run_bytes, ..Default::default() };
            STORED_OPENS.set(0);
            build(&path, dir.path(), &inputs, &options).unwrap();
            assert!(fs::read(&path).unwrap() == expected);
            assert_eq!(STORED_OPENS.get(), opens);
        }
    }

    /// Chunks whose hashes are equal are the same unit only if their bytes are.
    #[test]
    fn colliding_chunks_are_told_apart_by_their_bytes() {
        let dir = tempfile::tempdir().unwrap();
        // Every chunk has the hash 0.
        let chunking = Chunking { hash_mask: 0, ..Chunking::new(16, 16, 16, 8).unwrap() };
        assert_eq!(chunking.hash(1, b"AAAA"), chunking.hash(2, b"BBBB"));
        let files = [
            b"AAAA".to_vec(),
            b"BBBB".to_vec(),
            b"AAAA".to_vec(),
            b"0123456789abcdefBBBB".to_vec(),
            b"fedcba98765432100123456789abcdefBBBB".to_vec(),
        ];
        let inputs = write_inputs(dir.path(), &files);
        let path = dir.path().join("segment");
        let options = BuildOptions { chunking: Some(chunking), ..Default::default() };
        build(&path, dir.path(), &inputs, &options).unwrap();
        assert!(fs::read(&path).unwrap() == reference(dir.path(), &files, chunking));
        let segment = Segment::open(&path).unwrap();
        segment.verify().unwrap();
        // AAAA, BBBB, 0123456789abcdef and its seam with BBBB, fedcba9876543210 and its seam.
        assert_eq!(segment.units().unwrap().count, 6);
        let select = |ir: &str| {
            let query = crate::Query::from_json(ir).unwrap();
            crate::select(&[&segment], &query, None).unwrap().ids
        };
        assert_eq!(select(r#"{"near":{"lit":"41414141"},"span":4}"#), [0, 2]);
        assert_eq!(select(r#"{"near":{"lit":"42424242"},"span":4}"#), [1, 3, 4]);
        assert_eq!(select(r#"{"near":{"lit":"6566424242"},"span":5}"#), [3, 4]);
    }

    /// Units that no run holds are indexed when the build is run again, and no others.
    #[test]
    fn a_chunked_build_fills_the_gaps_between_its_runs() {
        let dir = tempfile::tempdir().unwrap();
        let chunking = Chunking::new(64, 128, 512, 32).unwrap();
        let mut state = 1u64;
        let mut bytes = |len: usize| -> Vec<u8> {
            let next = |state: &mut u64| {
                *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (*state >> 56) as u8
            };
            (0..len).map(|_| next(&mut state)).collect()
        };
        let shared = bytes(5000);
        let mut files: Vec<Vec<u8>> = (0..20).map(|i| bytes(3000 + 500 * i)).collect();
        files.extend((0..10).map(|i| [bytes(700), shared[i * 100..].to_vec()].concat()));
        files.push(Vec::new());
        let inputs = write_inputs(dir.path(), &files);
        let path = dir.path().join("segment");
        let scratch = dir.path().join("s2-build-segment");
        let options = BuildOptions {
            workers: 1,
            run_bytes: 1 << 14,
            chunking: Some(chunking),
            ..Default::default()
        };
        // A trailing slash stops the publish link and leaves the plan.
        let blocked = dir.path().join("segment/");
        assert!(build(&blocked, dir.path(), &inputs, &options).is_err());

        // Back to before the first run, then spill them all.
        let manifest = fs::read_to_string(scratch.join("manifest")).unwrap();
        let header = manifest.lines().next().unwrap();
        fs::write(scratch.join("manifest"), format!("{header}\n")).unwrap();
        fs::remove_file(scratch.join("checkpoint")).unwrap();
        let fingerprint = header.rsplit(' ').next().unwrap();
        let plan = Plan::load(&scratch.join("units"), inputs.len(), chunking).unwrap().unwrap();
        let table = OpenOptions::new().write(true).open(scratch.join("files")).unwrap();
        let mut opened = Scratch::open(&scratch, fingerprint, 0).unwrap();
        shingle(&mut opened, &table, &inputs, Some(&plan), &options).unwrap();
        let runs: Vec<_> = opened.runs.iter().map(|run| run.files.clone()).collect();
        drop(opened);
        assert!(runs.len() > 8 && runs.windows(2).all(|pair| pair[0].end == pair[1].start));
        let ids = plan.units() + inputs.len() as u32;
        assert_eq!((runs[0].start, runs.last().unwrap().end), (0, ids));

        // Lose every other run. The files of the lost ones are deleted on opening.
        let manifest = fs::read_to_string(scratch.join("manifest")).unwrap();
        let kept: Vec<&str> = manifest.lines().step_by(2).collect();
        fs::write(scratch.join("manifest"), kept.join("\n") + "\n").unwrap();
        build(&path, dir.path(), &inputs, &options).unwrap();
        assert!(fs::read(&path).unwrap() == reference(dir.path(), &files, chunking));
    }
    /// A file that is not what it was when the plan was made stops the
    /// build: other files with its chunks would be listed by its grams.
    #[test]
    fn a_file_changed_after_planning_stops_the_build() {
        let dir = tempfile::tempdir().unwrap();
        let chunking = Chunking::new(64, 128, 512, 32).unwrap();
        let twice: Vec<u8> =
            (0..6000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        let files = [twice.clone(), twice.clone(), b"something else".repeat(40)];
        let inputs = write_inputs(dir.path(), &files);
        // A trailing slash stops the publish link and leaves the plan.
        let path = dir.path().join("segment/");
        let scratch = dir.path().join("s2-build-segment");
        let options = BuildOptions { workers: 1, chunking: Some(chunking), ..Default::default() };
        assert!(build(&path, dir.path(), &inputs, &options).is_err());
        let manifest = fs::read_to_string(scratch.join("manifest")).unwrap();
        let header = manifest.lines().next().unwrap();
        let plan = Plan::load(&scratch.join("units"), inputs.len(), chunking).unwrap().unwrap();
        // Indexes all of it again, with the plan made before.
        let index = || {
            fs::write(scratch.join("manifest"), format!("{header}\n")).unwrap();
            let _ = fs::remove_file(scratch.join("checkpoint"));
            let table = OpenOptions::new().write(true).open(scratch.join("files")).unwrap();
            let fingerprint = header.rsplit(' ').next().unwrap();
            let mut opened = Scratch::open(&scratch, fingerprint, 0).unwrap();
            shingle(&mut opened, &table, &inputs, Some(&plan), &options).map_err(|e| e.to_string())
        };
        let changed = |result: std::result::Result<(), String>| {
            result.is_err_and(|error| error.contains("changed during the build"))
        };
        assert_eq!(index(), Ok(()));
        // The first file brings in the chunks of both. Other bytes of the
        // same length, then fewer, then more.
        let mut other = twice.clone();
        other[3000] ^= 1;
        for bytes in [&other[..], &twice[..5999], &[&twice[..], b"more"].concat()] {
            fs::write(&inputs[0].1, bytes).unwrap();
            assert!(changed(index()));
        }
        fs::write(&inputs[0].1, &twice).unwrap();
        // The second brings in no unit, and is read only for its 3-byte grams.
        for bytes in [&other[..], &twice[..5999], &[&twice[..], b"more"].concat()] {
            fs::write(&inputs[1].1, bytes).unwrap();
            assert!(changed(index()));
        }
        fs::write(&inputs[1].1, &twice).unwrap();
        assert_eq!(index(), Ok(()));
    }
}
