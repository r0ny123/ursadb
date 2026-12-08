//! Compaction: several segments merged into one.
//!
//! The files of the inputs keep their order: those of the first segment come
//! first, then those of the second, and so on, so a file's new id is its old
//! one plus the file counts of the segments before its own. The list of a
//! gram is then its lists in the inputs put end to end, and the result is,
//! byte for byte, the segment a single build over all the files would write.
//!
//! Memory: one cursor per input and the longest posting list, 4 bytes per
//! file. The inputs are read through their mappings, and the pages read are
//! handed back as the merge moves on.

use crate::parallel::{lock_dir, sync_dir};
use crate::reader::RELEASE_BYTES;
use crate::writer::part_paths;
use crate::{
    beside, Error, FileEntry, Kind, Result, Segment, SegmentWriter, Slice, CAP_ALL, CAP_SIZE,
};
use std::cmp::Reverse;
use std::collections::binary_heap::{BinaryHeap, PeekMut};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Locks the working directory. What is in it is deleted, so it must be
/// ours: empty, or what a compaction of the same name left.
fn own(dir: &Path) -> Result<File> {
    let lock = lock_dir(dir)?;
    let parts = part_paths(dir);
    for entry in fs::read_dir(dir)? {
        if !parts.contains(&entry?.path()) {
            return Err(Error::Invalid("scratch directory holds something else"));
        }
    }
    Ok(lock)
}

/// Removes the working directory with what a compaction leaves in it.
fn remove(dir: &Path) -> io::Result<()> {
    for part in part_paths(dir) {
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
/// The inputs must agree in capabilities and slice. They are only read, and
/// trusted to be what [`Segment::verify`] accepts.
///
/// The work is done in a directory of its own that this creates inside
/// `scratch`, an existing directory on the filesystem of `output`. The
/// segment is read back and verified there and appears at `output` only
/// then; the directory is removed afterwards, also when the compaction
/// fails, and nothing else in `scratch` is touched. Only a killed compaction
/// leaves the directory behind. Calling this again then starts over, or, if
/// the segment had been published already, just tidies up: a segment found
/// at `output` beside such a directory counts as published if it has the
/// capabilities, the slice and, row for row, the files of the inputs.
pub fn compact(output: &Path, scratch: &Path, inputs: &[Segment]) -> Result<()> {
    let first = inputs.first().ok_or(Error::Invalid("nothing to compact"))?;
    let shape = |segment: &Segment| (segment.capabilities() & CAP_ALL, segment.slice());
    if inputs.iter().any(|input| shape(input) != shape(first)) {
        return Err(Error::Invalid("segments differ in capabilities or slice"));
    }
    // Their lists hold unit ids, which the merge below would take for files.
    if inputs.iter().any(|input| input.units().is_some()) {
        return Err(Error::Invalid("chunked segments cannot be compacted"));
    }
    let mut files = 0u32;
    for input in inputs {
        files = files
            .checked_add(input.file_count())
            .ok_or(Error::Invalid("too many files for one segment"))?;
    }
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
        let same =
            |published: Segment| holds(&published, caps, slice, inputs.iter().flat_map(table));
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
    let merged = merge(&dir, output, inputs, files);
    // Nothing in the directory is of use to another attempt.
    let removed = remove(&dir);
    merged?;
    Ok(removed?)
}

/// Writes the segment in `dir` and publishes it.
fn merge(dir: &Path, output: &Path, inputs: &[Segment], files: u32) -> Result<()> {
    let (caps, slice) = (inputs[0].capabilities() & CAP_ALL, inputs[0].slice());
    // The id of each input's first file in the output.
    let offsets: Vec<u32> = inputs
        .iter()
        .scan(0, |next, input| Some(std::mem::replace(next, *next + input.file_count())))
        .collect();
    let mut writer = SegmentWriter::create_in(dir, output, caps, slice, files)?;
    let (mut ids, mut list) = (Vec::new(), Vec::new());
    let mut released = 0;
    for kind in Kind::ALL.into_iter().filter(|kind| caps & kind.cap() != 0) {
        let mut cursors =
            inputs.iter().map(|input| input.cursor(kind)).collect::<Result<Vec<_>>>()?;
        // The next gram of each input that has one, and its list.
        let mut heap = BinaryHeap::new();
        let mut lists = Vec::new();
        for (at, cursor) in cursors.iter_mut().enumerate() {
            let next = cursor.next()?;
            heap.extend(next.map(|(gram, _)| Reverse((gram, at))));
            lists.push(next.map(|(_, list)| list));
        }
        let mut current = None;
        while let Some(mut top) = heap.peek_mut() {
            let Reverse((gram, at)) = *top;
            if current != Some(gram) {
                if let Some(done) = current.replace(gram) {
                    writer.push(kind, done, &ids)?;
                }
                ids.clear();
                if writer.written() - released >= RELEASE_BYTES as u64 {
                    released = writer.written();
                    cursors.iter_mut().for_each(|cursor| cursor.release());
                }
            }
            // Inputs come up in their order, so the ids stay ascending.
            lists[at].expect("in the heap").decode(&mut list)?;
            ids.extend(list.iter().map(|id| id + offsets[at]));
            match cursors[at].next()? {
                Some((gram, list)) => {
                    lists[at] = Some(list);
                    *top = Reverse((gram, at));
                }
                None => drop(PeekMut::pop(top)),
            }
        }
        if let Some(gram) = current {
            writer.push(kind, gram, &ids)?;
        }
    }
    writer.finish(inputs.iter().flat_map(table))
}
