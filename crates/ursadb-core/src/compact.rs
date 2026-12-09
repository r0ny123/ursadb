//! Compaction: several segments merged into one.
//!
//! The files of the inputs keep their order: those of the first segment come
//! first, then those of the second, and so on, so a file's new id is its old
//! one plus the file counts of the segments before its own. The list of a
//! gram is then its lists in the inputs put end to end. For whole-file
//! segments the result is the same as one build over all the files.
//! A chunked merge also appends the units in input order, keeping each
//! chunk or seam and the files it belongs to.
//!
//! Workers merge independent gram partitions. The writer appends them in
//! order, so the result is independent of how many workers were used.
//!
//! A worker keeps at most [`PARTITION_BUFFER`] bytes of a partition's lists
//! in memory and spills the rest to a file in the compaction's working
//! directory, which the writer copies into the segment in order. Memory is
//! thus about `workers x PARTITION_BUFFER` (1 GiB at the default 8 workers),
//! whatever the size of the inputs.

use crate::parallel::{lock_dir, sync_dir};
use crate::reader::{Cursor, PartitionStart, RELEASE_BYTES};
use crate::units::{group_ends, unit_header};
use crate::writer::{part_paths, Partition};
use crate::{
    beside, BuildOptions, Chunking, Error, FileEntry, Kind, Result, Segment, SegmentWriter, Slice,
    CAP_ALL, CAP_SIZE, CAP_UNITS, CAP_UNIT_GROUPS, PARTITIONS,
};
use std::cmp::Reverse;
use std::collections::binary_heap::{BinaryHeap, PeekMut};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};

// Lists of a partition beyond this are spilled to a file by the worker.
const PARTITION_BUFFER: usize = 128 << 20;

const SPILL_PREFIX: &str = "spill-";

fn spill_path(dir: &Path, part: usize) -> std::path::PathBuf {
    dir.join(format!("{SPILL_PREFIX}{part}.part"))
}

fn is_spill(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(SPILL_PREFIX) && name.ends_with(".part"))
}

/// Locks the working directory. What is in it is deleted, so it must be
/// ours: empty, or what a compaction of the same name left.
fn own(dir: &Path) -> Result<File> {
    let lock = lock_dir(dir)?;
    let parts = part_paths(dir);
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if !parts.contains(&path) && !is_spill(&path) {
            return Err(Error::Invalid("scratch directory holds something else"));
        }
    }
    Ok(lock)
}

/// Removes the working directory with what a compaction leaves in it.
fn remove(dir: &Path) -> io::Result<()> {
    let mut doomed: Vec<_> = part_paths(dir).into();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if is_spill(&path) {
            doomed.push(path);
        }
    }
    for part in doomed {
        match fs::remove_file(part) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    fs::remove_dir(dir)
}

/// The rows of a segment's file table.
fn table(segment: &Segment) -> impl Iterator<Item = FileEntry> + '_ {
    let sized = segment.capabilities() & CAP_SIZE != 0;
    (0..segment.file_count()).map(move |id| {
        // Both columns were measured against the file count on opening.
        let (catalog_id, sha256) = segment.file_id(id).expect("id in range");
        let size = if sized { segment.size(id).expect("id in range") } else { 0 };
        FileEntry { catalog_id, size, sha256 }
    })
}

/// Whether `segment` has these capabilities and slice and, row for row, these
/// files; their sizes count only where it has a size column.
pub(crate) fn holds(
    segment: &Segment,
    caps: u32,
    slice: Option<Slice>,
    files: impl IntoIterator<Item = FileEntry>,
) -> bool {
    let sized = segment.capabilities() & CAP_SIZE != 0;
    let files =
        files.into_iter().map(|file| FileEntry { size: if sized { file.size } else { 0 }, ..file });
    (segment.capabilities() & CAP_ALL, segment.slice()) == (caps, slice) && table(segment).eq(files)
}

/// Merges `inputs`, in this order, into one segment at `output`.
///
/// The inputs must agree in capabilities, slice and chunk parameters. They
/// are only read, and trusted to be what [`Segment::verify`] accepts.
///
/// The work is done in a directory of its own that this creates inside
/// `scratch`, an existing directory on the filesystem of `output`. The
/// segment's section checksums are read back there and it appears at `output` only
/// then; the directory is removed afterwards, also when the compaction
/// fails, and nothing else in `scratch` is touched. Only a killed compaction
/// leaves the directory behind. Calling this again then starts over, or, if
/// the segment had been published already, just tidies up: a segment found
/// at `output` beside such a directory counts as published if it has the
/// capabilities, the slice and, row for row, the files and units of the inputs.
pub fn compact(output: &Path, scratch: &Path, inputs: &[Segment]) -> Result<()> {
    compact_with_workers(output, scratch, inputs, BuildOptions::default().workers)
}

/// Like [`compact`], with an explicit number of partition workers.
pub fn compact_with_workers(
    output: &Path,
    scratch: &Path,
    inputs: &[Segment],
    workers: usize,
) -> Result<()> {
    compact_with_buffer(output, scratch, inputs, workers, PARTITION_BUFFER)
}

/// Like [`compact_with_workers`], with the bytes of a partition's lists a
/// worker keeps in memory before it spills them. The output does not depend on it.
#[doc(hidden)]
pub fn compact_with_buffer(
    output: &Path,
    scratch: &Path,
    inputs: &[Segment],
    workers: usize,
    buffer: usize,
) -> Result<()> {
    if workers == 0 {
        return Err(Error::Invalid("compaction needs at least one worker"));
    }
    let first = inputs.first().ok_or(Error::Invalid("nothing to compact"))?;
    let shape = |segment: &Segment| (segment.capabilities() & CAP_ALL, segment.slice());
    if inputs.iter().any(|input| shape(input) != shape(first)) {
        return Err(Error::Invalid("segments differ in capabilities or slice"));
    }
    let compaction = Compaction::new(inputs)?;
    let name = output.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut dir = OsString::from("s2-compact-");
    dir.push(name);
    let dir = scratch.join(dir);
    // The segment is published by hard link from the working directory.
    if fs::metadata(scratch)?.dev() != fs::metadata(beside(output))?.dev() {
        return Err(Error::Invalid("scratch directory is not on the segment's filesystem"));
    }

    let exists = || Error::from(io::Error::from(io::ErrorKind::AlreadyExists));
    if fs::symlink_metadata(output).is_ok() {
        // Ours only if a compaction of these inputs was interrupted between
        // publishing it and removing its directory.
        let _lock = match own(&dir) {
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Err(exists()),
            lock => lock?,
        };
        let (caps, slice) = shape(first);
        let same = |published: Segment| {
            holds(&published, caps, slice, inputs.iter().flat_map(table))
                && compaction.matches_units(&published)
        };
        if !Segment::open(output).is_ok_and(same) {
            return Err(exists());
        }
        // The link may be newer than the last sync of its directory.
        sync_dir(beside(output))?;
        return Ok(remove(&dir)?);
    }

    match fs::create_dir(&dir) {
        Ok(()) => sync_dir(scratch)?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let _lock = own(&dir)?;
    let merged = compaction.merge(&dir, output, workers, buffer);
    // Nothing in the directory is of use to another attempt.
    let removed = remove(&dir);
    merged?;
    Ok(removed?)
}

#[derive(Clone, Copy, Default)]
struct Counts {
    files: u32,
    units: u32,
}

impl Counts {
    fn add(self, files: u32, units: u32) -> Result<Self> {
        let files = self
            .files
            .checked_add(files)
            .ok_or(Error::Invalid("too many files for one segment"))?;
        let units = self
            .units
            .checked_add(units)
            .filter(|units| units.checked_add(files).is_some())
            .ok_or(Error::Invalid("too many files and units for one segment"))?;
        Ok(Self { files, units })
    }
}

struct Compaction<'a> {
    inputs: &'a [Segment],
    offsets: Vec<Counts>,
    total: Counts,
    chunking: Option<Chunking>,
    bytes: [u64; 2],
    groups: Vec<(u32, u32)>,
}

impl<'a> Compaction<'a> {
    fn new(inputs: &'a [Segment]) -> Result<Self> {
        let chunking = inputs[0].units().map(|units| units.chunking);
        let mut total = Counts::default();
        let mut offsets = Vec::with_capacity(inputs.len());
        let mut groups = Vec::new();
        let mut bytes = [0u64; 2];
        for input in inputs {
            let units = input.units();
            if units.is_some() != chunking.is_some() {
                return Err(Error::Invalid("cannot mix chunked and unchunked segments"));
            }
            let first = total;
            offsets.push(first);
            total = total.add(input.file_count(), units.map_or(0, |units| units.count))?;
            if let Some(units) = units {
                if Some(units.chunking) != chunking {
                    return Err(Error::Invalid("segments differ in chunk parameters"));
                }
                for (sum, add) in bytes.iter_mut().zip([units.input_bytes, units.unique_bytes]) {
                    *sum =
                        sum.checked_add(add).ok_or(Error::Invalid("chunk byte count overflow"))?;
                }
                groups.extend(
                    group_ends(input.unit_group_bytes())
                        .map(|(file, unit)| (first.files + file, first.units + unit)),
                );
                if input.file_count() != 0 {
                    groups.push((total.files, total.units));
                } else if units.count != 0 {
                    return Err(Error::Corrupt("units without files"));
                }
            }
        }
        // The last group's ends are the counts already in the headers.
        groups.pop();
        Ok(Self { inputs, offsets, total, chunking, bytes, groups })
    }

    fn matches_units(&self, published: &Segment) -> bool {
        match (self.chunking, published.unit_bytes()) {
            (None, None) => true,
            (Some(chunking), Some(mut stored)) => {
                self.write_units(chunking, &mut |bytes| {
                    stored = stored.strip_prefix(bytes).ok_or(Error::Corrupt("different units"))?;
                    Ok(())
                })
                .is_ok()
                    && stored.is_empty()
            }
            _ => false,
        }
    }

    /// Copies the unit table in columns, shifting membership offsets and file ids.
    fn write_units(
        &self,
        chunking: Chunking,
        out: &mut dyn FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        out(&unit_header(chunking, self.total.units, self.bytes))?;
        let mut buf = Vec::with_capacity(1 << 16);
        {
            let mut push = |bytes: &[u8]| -> Result<()> {
                buf.extend_from_slice(bytes);
                if buf.len() >= 1 << 16 {
                    out(&buf)?;
                    buf.clear();
                }
                Ok(())
            };
            let mut base = 0u64;
            push(&0u64.to_le_bytes())?;
            for input in self.inputs {
                let (starts, files) = input.unit_columns();
                let limit = (files.len() / 4) as u64;
                let mut prev = 0;
                let mut starts = starts.as_chunks::<8>().0.iter().copied().map(u64::from_le_bytes);
                if starts.next() != Some(0) {
                    return Err(Error::Corrupt("unit memberships do not start at zero"));
                }
                let next =
                    base.checked_add(limit).ok_or(Error::Invalid("too many unit memberships"))?;
                for end in starts {
                    if end <= prev || end > limit {
                        return Err(Error::Corrupt("unit membership bounds"));
                    }
                    push(&(base + end).to_le_bytes())?;
                    prev = end;
                }
                base = next;
            }
            for (input, first) in self.inputs.iter().zip(&self.offsets) {
                for &id in input.unit_columns().1.as_chunks::<4>().0 {
                    let id = u32::from_le_bytes(id);
                    if id >= input.file_count() {
                        return Err(Error::Corrupt("unit file out of range"));
                    }
                    push(&(first.files + id).to_le_bytes())?;
                }
            }
            for &(file, unit) in &self.groups {
                push(&file.to_le_bytes())?;
                push(&unit.to_le_bytes())?;
            }
        }
        out(&buf)
    }

    /// Writes the segment in `dir` and publishes it.
    fn merge(&self, dir: &Path, output: &Path, workers: usize, buffer: usize) -> Result<()> {
        let inputs = self.inputs;
        let (caps, slice) = (inputs[0].capabilities() & CAP_ALL, inputs[0].slice());
        let mut writer = SegmentWriter::create_in(dir, output, caps, slice, self.total.files)?;
        if self.chunking.is_some() {
            writer = writer.chunked(self.total.units)?;
        }
        for kind in Kind::ALL.into_iter().filter(|kind| caps & kind.cap() != 0) {
            let ids = |counts: Counts| {
                if self.chunking.is_some() && kind.lists_units() {
                    counts.units
                } else {
                    counts.files
                }
            };
            let offsets: Vec<_> = self.offsets.iter().copied().map(ids).collect();
            if workers == 1 {
                let cursors = inputs
                    .iter()
                    .zip(&offsets)
                    .map(|(input, &offset)| Ok((input.cursor(kind)?, offset)))
                    .collect::<Result<_>>()?;
                MergeLists::default().write(cursors, &mut writer, kind)?;
            } else {
                merge_partitions(
                    &mut writer,
                    dir,
                    kind,
                    inputs,
                    &offsets,
                    ids(self.total),
                    workers,
                    buffer,
                )?;
            }
        }
        let files = inputs.iter().flat_map(table);
        match self.chunking {
            None => writer.finish(files),
            Some(chunking) => {
                let caps = CAP_UNITS | if self.groups.is_empty() { 0 } else { CAP_UNIT_GROUPS };
                writer.finish_with_units(files, caps, |out| self.write_units(chunking, out))
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_partitions(
    writer: &mut SegmentWriter,
    dir: &Path,
    kind: Kind,
    inputs: &[Segment],
    offsets: &[u32],
    universe: u32,
    workers: usize,
    buffer: usize,
) -> Result<()> {
    let starts: Vec<Vec<Option<PartitionStart>>> =
        inputs.iter().map(|input| input.partition_starts(kind)).collect::<Result<_>>()?;
    let mut parts = (0..PARTITIONS).filter(|&part| starts.iter().any(|s| s[part].is_some()));
    let cursors = |part: usize| {
        inputs
            .iter()
            .zip(offsets)
            .zip(&starts)
            .filter_map(|((input, &offset), starts)| {
                starts[part].map(|start| Ok((input.partition_cursor(kind, part, start)?, offset)))
            })
            .collect::<Result<Vec<_>>>()
    };
    let initial: Vec<_> = parts.by_ref().take(workers).collect();
    if initial.is_empty() {
        return Ok(());
    }
    // `None` when the worker stopped: the first error is in `first`.
    type Encoded = Option<Partition>;
    let (jobs, queue) = mpsc::channel::<(usize, Partition, mpsc::SyncSender<Encoded>)>();
    let queue = Mutex::new(queue);
    let cursors = &cursors;
    // Set on the first error, so that queued partitions are not started.
    let abort = AtomicBool::new(false);
    let first: Mutex<Option<Error>> = Mutex::new(None);
    let fail = |error: Error| {
        abort.store(true, Ordering::Relaxed);
        first.lock().unwrap().get_or_insert(error);
    };
    let (abort, fail) = (&abort, &fail);
    std::thread::scope(|scope| {
        for _ in &initial {
            let queue = &queue;
            scope.spawn(move || {
                let mut merger = MergeLists::default();
                loop {
                    let job = queue.lock().unwrap().recv();
                    let Ok((part, mut encoded, done)) = job else { break };
                    let result = if abort.load(Ordering::Relaxed) {
                        None
                    } else {
                        let merged = cursors(part).and_then(|cursors| {
                            merger.run(cursors, |gram, ids| {
                                encoded.push_ascending(gram, ids)?;
                                if encoded.buffered_lists() >= buffer {
                                    encoded.spill_to(&spill_path(dir, part))?;
                                }
                                Ok(!abort.load(Ordering::Relaxed))
                            })
                        });
                        match merged {
                            Ok(true) => Some(encoded),
                            Ok(false) => None,
                            Err(error) => {
                                fail(error);
                                None
                            }
                        }
                    };
                    drop(done.send(result));
                }
            });
        }
        let append = move || -> Result<()> {
            let submit = |part, encoded| {
                let (done, result) = mpsc::sync_channel(1);
                jobs.send((part, encoded, done)).unwrap();
                (part, result)
            };
            let universe = u64::from(universe);
            let mut pending: VecDeque<_> =
                initial.into_iter().map(|part| submit(part, Partition::new(universe))).collect();
            // Keep the same number of partitions in flight and write in gram order.
            while let Some((_, result)) = pending.pop_front() {
                let Some(mut encoded) =
                    result.recv().map_err(|_| Error::Invalid("compaction worker stopped"))?
                else {
                    return Err(Error::Invalid("compaction aborted"));
                };
                writer.push_partition(kind, &mut encoded)?;
                if let Some(next) = parts.next() {
                    encoded.reset(universe);
                    pending.push_back(submit(next, encoded));
                }
            }
            Ok(())
        };
        if let Err(error) = append() {
            fail(error);
        }
    });
    first.into_inner().unwrap().map_or(Ok(()), Err)
}

#[derive(Default)]
struct MergeLists {
    ids: Vec<u32>,
    list: Vec<u32>,
}

impl MergeLists {
    fn write(
        &mut self,
        cursors: Vec<(Cursor<'_>, u32)>,
        writer: &mut SegmentWriter,
        kind: Kind,
    ) -> Result<()> {
        self.run(cursors, |gram, ids| {
            writer.push(kind, gram, ids)?;
            Ok(true)
        })?;
        Ok(())
    }

    /// Concatenates a gram's lists in input order, after shifting their ids.
    fn run(
        &mut self,
        mut cursors: Vec<(Cursor<'_>, u32)>,
        mut push: impl FnMut(u32, &[u32]) -> Result<bool>,
    ) -> Result<bool> {
        let Self { ids, list } = self;
        ids.clear();
        let mut heap = BinaryHeap::new();
        let mut lists = Vec::new();
        for (at, (cursor, _)) in cursors.iter_mut().enumerate() {
            let next = cursor.next()?;
            heap.extend(next.map(|(gram, _)| Reverse((gram, at))));
            lists.push(next.map(|(_, list)| list));
        }
        let mut current = None;
        let mut decoded = 0;
        while let Some(mut top) = heap.peek_mut() {
            let Reverse((gram, at)) = *top;
            if current != Some(gram) {
                if let Some(done) = current.replace(gram) {
                    if !push(done, ids)? {
                        return Ok(false);
                    }
                }
                ids.clear();
                if decoded >= RELEASE_BYTES {
                    decoded = 0;
                    cursors.iter_mut().for_each(|(cursor, _)| cursor.release());
                }
            }
            // Inputs come up in their order, so the ids stay ascending.
            lists[at].expect("in the heap").decode(list)?;
            decoded += list.len() * size_of::<u32>();
            let (cursor, offset) = &mut cursors[at];
            ids.extend(list.iter().map(|id| id + *offset));
            match cursor.next()? {
                Some((gram, list)) => {
                    lists[at] = Some(list);
                    *top = Reverse((gram, at));
                }
                None => drop(PeekMut::pop(top)),
            }
        }
        cursors.iter_mut().for_each(|(cursor, _)| cursor.release());
        current.map_or(Ok(true), |gram| push(gram, ids))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_and_unit_counts_must_fit_together() {
        let almost_full = Counts { files: u32::MAX - 2, units: 1 };
        let full = almost_full.add(0, 1).unwrap();
        assert_eq!(full.files + full.units, u32::MAX);
        assert!(full.add(1, 0).is_err());
        assert!(full.add(0, 1).is_err());
        assert!(full.add(0, u32::MAX).is_err());
        assert!(Counts { files: u32::MAX, units: 0 }.add(1, 0).is_err());
    }
}
