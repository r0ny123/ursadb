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

use crate::reader::RELEASE_BYTES;
use crate::writer::part_paths;
use crate::{Error, FileEntry, Kind, Result, Segment, SegmentWriter, CAP_ALL, CAP_SIZE};
use std::cmp::Reverse;
use std::collections::binary_heap::{BinaryHeap, PeekMut};
use std::ffi::OsString;
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

/// Removes the working directory with what a compaction leaves in it. The
/// unpublished segment goes last, for as long as it is there it shows whose
/// the published one is.
fn remove(dir: &Path) -> io::Result<()> {
    for part in part_paths(dir).iter().rev() {
        match fs::remove_file(part) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    fs::remove_dir(dir)
}

/// Merges `inputs`, in this order, into one segment at `output`.
///
/// The inputs must agree in capabilities and slice. They are only read, and
/// trusted to be what [`Segment::verify`] accepts.
///
/// The work is done in a directory of its own that this creates inside
/// `scratch`, which must be on the filesystem of `output`. The segment is
/// read back and verified there and appears at `output` only then; the
/// directory is removed afterwards and nothing else in `scratch` is touched.
/// An interrupted compaction leaves only that directory behind. Calling this
/// again starts over, and where the segment had already been published it
/// just tidies up.
pub fn compact(output: &Path, scratch: &Path, inputs: &[Segment]) -> Result<()> {
    let first = inputs.first().ok_or(Error::Invalid("nothing to compact"))?;
    let (caps, slice) = (first.capabilities() & CAP_ALL, first.slice());
    if inputs.iter().any(|input| (input.capabilities() & CAP_ALL, input.slice()) != (caps, slice)) {
        return Err(Error::Invalid("segments differ in capabilities or slice"));
    }
    // The id of each input's first file in the output.
    let mut offsets = Vec::new();
    let mut files = 0u32;
    for input in inputs {
        offsets.push(files);
        files = files
            .checked_add(input.file_count())
            .ok_or(Error::Invalid("too many files for one segment"))?;
    }

    let name = output.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
    let mut dir = OsString::from("s2-compact-");
    dir.push(name);
    let dir = scratch.join(dir);
    // The segment is published by hard link from the working directory.
    fs::create_dir_all(scratch)?;
    let beside = output.parent().filter(|parent| !parent.as_os_str().is_empty());
    if fs::metadata(scratch)?.dev() != fs::metadata(beside.unwrap_or(Path::new(".")))?.dev() {
        return Err(Error::Invalid("scratch directory is not on the segment's filesystem"));
    }
    match fs::create_dir(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e.into()),
        _ => File::open(scratch)?.sync_all()?,
    }
    let lock = File::open(&dir)?;
    if lock.try_lock().is_err() {
        return Err(Error::Invalid("another compaction is using the scratch directory"));
    }
    // What is in the directory is deleted, so it must be ours: left by a
    // compaction of the same name that was interrupted.
    let parts = part_paths(&dir);
    for entry in fs::read_dir(&dir)? {
        if !parts.contains(&entry?.path()) {
            return Err(Error::Invalid("scratch directory holds something else"));
        }
    }
    if let Ok(published) = fs::symlink_metadata(output) {
        // Ours if it is the file we linked, interrupted before tidying up;
        // without that proof it is someone else's.
        let ours = fs::metadata(&parts[0])
            .is_ok_and(|part| (part.dev(), part.ino()) == (published.dev(), published.ino()));
        remove(&dir)?;
        return if ours {
            Ok(())
        } else {
            Err(io::Error::from(io::ErrorKind::AlreadyExists).into())
        };
    }

    let mut writer = SegmentWriter::create_in(&dir, output, caps, slice, files)?;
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
        let mut push = |gram, ids: &[u32]| {
            let written = writer.written();
            if written - released >= RELEASE_BYTES as u64 {
                released = written;
                inputs.iter().for_each(Segment::release);
            }
            writer.push(kind, gram, ids)
        };
        let mut current = None;
        while let Some(mut top) = heap.peek_mut() {
            let Reverse((gram, at)) = *top;
            if current != Some(gram) {
                if let Some(done) = current.replace(gram) {
                    push(done, &ids)?;
                }
                ids.clear();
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
            push(gram, &ids)?;
        }
    }
    let table = inputs.iter().flat_map(|input| {
        (0..input.file_count()).map(move |id| {
            // Both tables were measured against the file count on opening.
            let (catalog_id, sha256) = input.file_id(id).expect("id in range");
            let size = if caps & CAP_SIZE != 0 { input.size(id).expect("id in range") } else { 0 };
            FileEntry { catalog_id, size, sha256 }
        })
    });
    writer.finish(table)?;
    Ok(remove(&dir)?)
}
