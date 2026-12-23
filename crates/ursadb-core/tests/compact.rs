//! Compacting segments must write the very bytes one build over all their files does.

use std::fs;
use std::path::{Path, PathBuf};
use ursadb_core::{
    compact, compact_with_buffer, compact_with_workers, Builder, Error, Segment, Slice, CAP_ALL,
    CAP_G4, CAP_SIZE,
};

/// Files that share many grams and have some of their own, and an empty one.
fn corpus() -> Vec<Vec<u8>> {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut bytes = |len: usize, alphabet: &[u8]| -> Vec<u8> {
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            alphabet[state as usize % alphabet.len()]
        };
        (0..len).map(|_| next()).collect()
    };
    let any: Vec<u8> = (0..=255).collect();
    let mut files = vec![Vec::new()];
    for i in 0..20 {
        files.push(bytes(500 + 700 * i, &any));
        files.push(bytes(3000, b"abcd"));
        files.push(bytes(200, b"wide text").iter().flat_map(|&c| [c, 0]).collect());
    }
    files.push(bytes(1 << 20, &any)); // packed
    files
}

/// The reference segment of `files`, whose catalog ids start at `first`.
fn segment(path: &Path, caps: u32, slice: Option<Slice>, first: usize, files: &[Vec<u8>]) {
    let mut builder = Builder::new(caps, slice);
    for (i, data) in files.iter().enumerate() {
        builder.add((first + i) as u64, data).unwrap();
    }
    builder.finish(path).unwrap();
}

/// Builds `files` as segments of the given file counts, in order.
fn parts(dir: &Path, slice: Option<Slice>, files: &[Vec<u8>], counts: &[usize]) -> Vec<PathBuf> {
    let mut first = 0;
    let mut paths = Vec::new();
    for (i, count) in counts.iter().enumerate() {
        paths.push(dir.join(format!("part{i}")));
        segment(&paths[i], CAP_ALL, slice, first, &files[first..first + count]);
        first += count;
    }
    assert_eq!(first, files.len());
    paths
}

fn open(paths: &[PathBuf]) -> Vec<Segment> {
    paths.iter().map(|path| Segment::open(path).unwrap()).collect()
}

#[test]
fn compaction_equals_one_build() {
    let files = corpus();
    for slice in [None, Some("1..4096/7"), Some("1536..1600")] {
        let slice = slice.map(|text| text.parse::<Slice>().unwrap());
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole");
        segment(&whole, CAP_ALL, slice, 0, &files);
        let whole = fs::read(whole).unwrap();
        // The compaction works in a directory of its own inside the one it
        // is given and leaves everything else there alone.
        let scratch = dir.path().join("scratch");
        fs::create_dir(&scratch).unwrap();
        fs::write(scratch.join("notes"), "keep me").unwrap();

        // Uneven segments, one without files, one alone, and many small ones.
        for counts in [&[25, 0, 1, 36][..], &[62], &[1; 62]] {
            let paths = parts(dir.path(), slice, &files, counts);
            let before: Vec<_> = paths.iter().map(|path| fs::read(path).unwrap()).collect();
            let output = dir.path().join("output");
            compact(&output, &scratch, &open(&paths)).unwrap();
            assert!(fs::read(&output).unwrap() == whole, "{slice:?} {counts:?}");
            let left: Vec<_> =
                scratch.read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(left, ["notes"], "only the compaction's own directory is removed");

            let again = compact(&output, &scratch, &open(&paths));
            assert!(matches!(again, Err(Error::Io(_))), "segments are never replaced");
            assert!(fs::read(&output).unwrap() == whole);
            assert_eq!(scratch.read_dir().unwrap().count(), 1);
            for (path, before) in paths.iter().zip(before) {
                assert!(fs::read(path).unwrap() == before, "inputs are only read");
                fs::remove_file(path).unwrap();
            }
            fs::remove_file(output).unwrap();
        }
    }
}

/// Another order of the inputs is another order of the files.
#[test]
fn files_follow_the_order_of_the_inputs() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus();
    let paths = parts(dir.path(), None, &files, &[40, 22]);
    let output = dir.path().join("output");
    compact(&output, dir.path(), &open(&[paths[1].clone(), paths[0].clone()])).unwrap();
    let swapped = Segment::open(&output).unwrap();
    swapped.verify().unwrap();
    assert_eq!(swapped.file_count(), 62);
    assert_eq!((swapped.file_id(0).unwrap().0, swapped.file_id(22).unwrap().0), (40, 0));
    assert_eq!(swapped.size(22 + 1).unwrap(), files[1].len() as u64);
}

#[test]
fn mismatched_segments_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = &corpus()[..4];
    let slice = |text: &str| Some(text.parse::<Slice>().unwrap());
    let kinds = [
        ("full", CAP_ALL, None),
        ("fewer kinds", CAP_G4 | CAP_SIZE, None),
        ("no sizes", CAP_ALL & !CAP_SIZE, None),
        ("slice", CAP_ALL, slice("0..64")),
        ("other slice", CAP_ALL, slice("0..64/2")),
    ];
    for (name, caps, slice) in kinds {
        segment(&dir.path().join(name), caps, slice, 0, files);
    }
    let output = dir.path().join("output");
    for (i, (a, ..)) in kinds.iter().enumerate() {
        for (b, ..) in &kinds[i + 1..] {
            let inputs = open(&[dir.path().join(a), dir.path().join(b)]);
            let result = compact(&output, dir.path(), &inputs);
            assert!(matches!(result, Err(Error::Invalid(_))), "{a} with {b}");
        }
    }
    assert!(matches!(compact(&output, dir.path(), &[]), Err(Error::Invalid(_))));
    // Nothing was started for any of them.
    assert_eq!(dir.path().read_dir().unwrap().count(), kinds.len());

    // Alike, each of them compacts.
    for (name, ..) in kinds {
        let path = dir.path().join(name);
        compact(&output, dir.path(), &open(&[path.clone(), path])).unwrap();
        let merged = Segment::open(&output).unwrap();
        merged.verify().unwrap();
        assert_eq!(merged.file_count(), 8, "{name}");
        fs::remove_file(&output).unwrap();
    }
}

/// What a kill can leave behind, at any point, is taken up by the next call.
#[test]
fn interrupted_compaction_starts_over() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus();
    let whole = dir.path().join("whole");
    segment(&whole, CAP_ALL, None, 0, &files);
    let whole = fs::read(whole).unwrap();
    let paths = parts(dir.path(), None, &files, &[30, 32]);
    let inputs = open(&paths);
    let output = dir.path().join("output");
    let own = dir.path().join("s2-compact-output");
    let [part, spool] = ["segment.part", "spool.part"].map(|name| own.join(name));

    // Killed while writing: half a segment and its spool.
    fs::create_dir(&own).unwrap();
    fs::write(&part, &whole[..whole.len() / 2]).unwrap();
    fs::write(&spool, "half a directory").unwrap();
    compact(&output, dir.path(), &inputs).unwrap();
    assert!(fs::read(&output).unwrap() == whole && !own.exists());

    // Killed after publishing, with any of its files not yet removed, or all
    // of them: the next call has nothing to do but tidy up.
    for left in [&[&part, &spool][..], &[&part], &[&spool], &[]] {
        fs::create_dir(&own).unwrap();
        left.iter().for_each(|path| fs::write(path, "left behind").unwrap());
        // The segment is not that of other inputs, nor of these in another order.
        for others in [&paths[..1], &[paths[1].clone(), paths[0].clone()]] {
            assert!(matches!(compact(&output, dir.path(), &open(others)), Err(Error::Io(_))));
            assert_eq!(own.read_dir().unwrap().count(), left.len());
        }
        compact(&output, dir.path(), &inputs).unwrap();
        assert!(fs::read(&output).unwrap() == whole && !own.exists(), "{left:?}");
    }

    // A segment of that name that is not ours stays as it is, and so does
    // the directory: it may be the one that segment was made in.
    fs::create_dir(&own).unwrap();
    fs::write(&part, &whole).unwrap();
    fs::write(&output, "someone else's").unwrap();
    assert!(matches!(compact(&output, dir.path(), &inputs), Err(Error::Io(_))));
    assert!(fs::read(&output).unwrap() == b"someone else's" && part.exists());
}

/// A compaction that fails takes its directory with it.
#[test]
fn failed_compaction_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let paths = parts(dir.path(), None, &corpus()[..3], &[2, 1]);
    let output = dir.path().join("output");
    let scratch = dir.path().join("scratch");
    assert!(matches!(compact(&output, &scratch, &open(&paths)), Err(Error::Io(_))));
    assert!(!scratch.exists(), "the scratch directory is not made for the caller");

    // An input damaged since it was verified: opening it does not notice.
    fs::create_dir(&scratch).unwrap();
    let mut damaged = fs::read(&paths[1]).unwrap();
    let postings = Segment::open(&paths[1]).unwrap().sections()[0].unwrap();
    damaged[postings.offset + postings.len / 2..][..16].fill(0xff);
    fs::write(&paths[1], damaged).unwrap();
    assert!(matches!(compact(&output, &scratch, &open(&paths)), Err(Error::Corrupt(_))));
    assert!(!output.exists());
    assert_eq!(scratch.read_dir().unwrap().count(), 0);
}

/// A directory that is not the compaction's own is never emptied or removed,
/// and one in use is left to its user.
#[test]
fn foreign_or_busy_scratch_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = open(&parts(dir.path(), None, &corpus()[..3], &[2, 1]));
    let output = dir.path().join("output");
    let own = dir.path().join("s2-compact-output");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("notes"), "keep me").unwrap();
    assert!(matches!(compact(&output, dir.path(), &inputs), Err(Error::Invalid(_))));
    assert_eq!(fs::read(own.join("notes")).unwrap(), b"keep me");
    fs::remove_file(own.join("notes")).unwrap();

    // A link to a directory is not followed: what is behind it is not ours.
    let elsewhere = dir.path().join("elsewhere");
    fs::rename(&own, &elsewhere).unwrap();
    fs::write(elsewhere.join("segment.part"), "keep me").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &own).unwrap();
    assert!(matches!(compact(&output, dir.path(), &inputs), Err(Error::Invalid(_))));
    assert_eq!(fs::read(elsewhere.join("segment.part")).unwrap(), b"keep me");
    fs::remove_file(&own).unwrap();
    fs::rename(&elsewhere, &own).unwrap();

    // Another compaction at work in the same directory holds this lock.
    let other = fs::File::open(&own).unwrap();
    other.lock().unwrap();
    assert!(matches!(compact(&output, dir.path(), &inputs), Err(Error::Invalid(_))));
    assert!(own.exists() && !output.exists());
    drop(other);
    compact(&output, dir.path(), &inputs).unwrap();
}

/// Partitions larger than a worker's buffer are spilled to files and copied
/// in order: the bytes are those of the serial merge, for any workers and buffer.
#[test]
fn spilled_partitions_equal_the_serial_merge() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus();
    let paths = parts(dir.path(), None, &files, &[25, 0, 1, 36]);
    let inputs = open(&paths);
    let scratch = dir.path().join("scratch");
    fs::create_dir(&scratch).unwrap();
    let output = dir.path().join("output");
    compact_with_workers(&output, &scratch, &inputs, 1).unwrap();
    let serial = fs::read(&output).unwrap();
    fs::remove_file(&output).unwrap();
    for workers in [2, 3, 8] {
        // Every list spills, a few lists spill, and nothing does.
        for buffer in [1, 64, 4096, 1 << 30] {
            compact_with_buffer(&output, &scratch, &inputs, workers, buffer).unwrap();
            assert!(fs::read(&output).unwrap() == serial, "{workers} workers, buffer {buffer}");
            Segment::open(&output).unwrap().verify().unwrap();
            assert_eq!(scratch.read_dir().unwrap().count(), 0, "spill files are removed");
            fs::remove_file(&output).unwrap();
        }
    }
}

/// An error with spilled partitions in flight, or a kill, leaves nothing behind.
#[test]
fn spill_files_are_cleaned_up() {
    let dir = tempfile::tempdir().unwrap();
    let paths = parts(dir.path(), None, &corpus(), &[30, 32]);
    let scratch = dir.path().join("scratch");
    fs::create_dir(&scratch).unwrap();
    let output = dir.path().join("output");

    // Spill files of a killed compaction are the compaction's own.
    let own = scratch.join("s2-compact-output");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("spill-7.part"), "left behind").unwrap();
    compact_with_buffer(&output, &scratch, &open(&paths), 4, 1).unwrap();
    assert_eq!(scratch.read_dir().unwrap().count(), 0);
    fs::remove_file(&output).unwrap();

    let mut damaged = fs::read(&paths[1]).unwrap();
    let postings = Segment::open(&paths[1]).unwrap().sections()[0].unwrap();
    damaged[postings.offset + postings.len / 2..][..16].fill(0xff);
    fs::write(&paths[1], damaged).unwrap();
    for workers in [2, 8] {
        let result = compact_with_buffer(&output, &scratch, &open(&paths), workers, 1);
        assert!(matches!(result, Err(Error::Corrupt(_))), "{workers} workers");
        assert!(!output.exists());
        assert_eq!(scratch.read_dir().unwrap().count(), 0);
    }
}
