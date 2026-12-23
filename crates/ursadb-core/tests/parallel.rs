//! The parallel builder must write the very bytes the reference builder does.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use ursadb_core::{
    build, BuildOptions, Builder, Error, FileEntry, Form, Kind, Segment, SegmentWriter, Slice,
    CAP_ALL, CAP_G3, CAP_G4, CAP_PACKED, CAP_SIZE, CAP_SLICE, CAP_W4,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, len: usize, alphabet: &[u8]) -> Vec<u8> {
        (0..len).map(|_| alphabet[self.next() as usize % alphabet.len()]).collect()
    }
}

/// Files with one-file lists all over gram space, shared grams, wide text and empty files.
fn corpus(rng: &mut Rng) -> Vec<Vec<u8>> {
    let any: Vec<u8> = (0..=255).collect();
    let mut files = Vec::new();
    for i in 0..30 {
        files.push(rng.bytes(500 + 300 * i, &any));
        files.push(rng.bytes(3000, b"abcd"));
        files.push(rng.bytes(200, b"wide text").iter().flat_map(|&c| [c, 0]).collect());
        files.push(rng.bytes(i % 5, &any));
    }
    files
}

/// Writes `files` into `dir` and lists them as build inputs.
fn inputs(dir: &Path, files: &[Vec<u8>]) -> Vec<(u64, PathBuf, Form)> {
    let write = |(i, data)| {
        let path = dir.join(format!("file{i}"));
        std::fs::write(&path, data).unwrap();
        (1000 + i as u64, path, Form::Raw)
    };
    files.iter().enumerate().map(write).collect()
}

fn reference(dir: &Path, files: &[Vec<u8>], caps: u32, slice: Option<Slice>) -> Vec<u8> {
    let path = dir.join("reference");
    let mut builder = Builder::new(caps, slice);
    for (i, data) in files.iter().enumerate() {
        builder.add(1000 + i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    bytes
}

#[test]
fn parallel_build_equals_reference() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus(&mut Rng(0x2545_f491_4f6c_dd1d));
    let inputs = inputs(dir.path(), &files);
    let slice = |text: &str| Some(text.parse::<Slice>().unwrap());
    // The build works in a directory of its own inside the one it is given
    // and leaves everything else there alone.
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    std::fs::write(scratch.join("notes"), "keep me").unwrap();
    // Tiny run buffers and fan-ins force many runs and several merge passes.
    for (name, slice, workers, run_bytes, fan_in) in [
        ("defaults", None, 4, 128 << 20, 256),
        ("one worker", None, 1, 1 << 14, 3),
        ("many passes", None, 3, 1 << 12, 2),
        ("stride", slice("1..4096/7"), 3, 1 << 12, 4),
        ("range", slice("1536..1600"), 2, 1 << 10, 2),
    ] {
        let segment = dir.path().join("segment");
        let options = BuildOptions { slice, workers, run_bytes, fan_in, ..Default::default() };
        let stats = build(&segment, &scratch, &inputs, &options).unwrap();
        let built = std::fs::read(&segment).unwrap();
        assert!(built == reference(dir.path(), &files, CAP_ALL, slice), "{name}");
        Segment::open(&segment).unwrap().verify().unwrap();

        let left: Vec<_> = scratch.read_dir().unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["notes"], "{name}: only the build's own directory is removed");
        assert_eq!(stats.segment, built.len() as u64);
        assert_eq!(stats.merged > 0, fan_in < 100, "{name}: merge passes");
        assert!(stats.spilled > 0 && stats.output > stats.segment, "{name}");
        assert!(stats.peak_scratch >= stats.segment, "{name}");
        // Run again, the build finds its segment done and writes nothing.
        let again = build(&segment, &scratch, &inputs, &options).unwrap();
        assert_eq!((again.segment, again.spilled + again.output), (stats.segment, 0), "{name}");
        assert!(std::fs::read(&segment).unwrap() == built, "{name}");
        std::fs::remove_file(segment).unwrap();
    }
}

#[test]
fn trigram_merge_keeps_file_order_across_many_runs() {
    let dir = tempfile::tempdir().unwrap();
    // Both ends of the same trigram partition occur in every run.
    let files: Vec<_> = (0..65).map(|id| vec![0x12, 0x30, 0, id, 0x12, 0x3f, 0xff]).collect();
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let options = BuildOptions { caps: CAP_G3, workers: 1, run_bytes: 1, ..Default::default() };
    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert_eq!(std::fs::read(&segment).unwrap(), reference(dir.path(), &files, CAP_G3, None));
}

/// A file larger than one read is cut across runs, and the pieces repeat grams.
#[test]
fn large_file_spans_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut large = rng.bytes((4 << 20) + 100_000, b"0123456789abcdef");
    large[(4 << 20) - 2..(4 << 20) + 6].copy_from_slice(b"s\0p\0l\0i\0"); // across the cut
    let files = vec![rng.bytes(5000, b"0123"), large, rng.bytes(5000, b"cdef")];
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let options = BuildOptions { workers: 2, run_bytes: 1 << 16, fan_in: 2, ..Default::default() };
    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert!(std::fs::read(&segment).unwrap() == reference(dir.path(), &files, CAP_ALL, None));
}

/// The first 4 MiB decide whether a file is packed.
#[test]
fn packed_files_equal_reference() {
    const MIB: usize = 1 << 20;
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let any: Vec<u8> = (0..=255).collect();
    let packed_tail = [vec![7; 4 * MIB], rng.bytes(200_000, &any)].concat();
    let plain_tail = [rng.bytes(4 * MIB, &any), vec![7; 200_000]].concat();
    let files = vec![
        rng.bytes(5000, &any),
        rng.bytes(MIB, &any),
        packed_tail,
        rng.bytes(MIB - 1, &any),
        plain_tail,
        // Just over and just under half of the windows are distinct.
        [rng.bytes(MIB / 2 + 2000, &any), vec![7; MIB / 2 - 2000]].concat(),
        [rng.bytes(MIB / 2 - 2000, &any), vec![7; MIB / 2 + 2000]].concat(),
    ];
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    for (caps, slice, run_bytes, packed) in [
        (CAP_ALL, None, 128 << 20, &[1, 4, 5][..]),
        (CAP_ALL & !CAP_SIZE, None, 1 << 16, &[1, 4, 5]),
        (CAP_G4 | CAP_W4, None, 128 << 20, &[]),
        (CAP_ALL, Some("0..512"), 128 << 20, &[]),
    ] {
        let slice = slice.map(|text| text.parse::<Slice>().unwrap());
        let reference = reference(dir.path(), &files, caps, slice);
        let options = BuildOptions { caps, slice, workers: 2, run_bytes, ..Default::default() };
        build(&segment, dir.path(), &inputs, &options).unwrap();
        assert!(std::fs::read(&segment).unwrap() == reference, "{caps} {slice:?}");
        let built = Segment::open(&segment).unwrap();
        built.verify().unwrap();
        let listed = built.postings(Kind::W4, 0).unwrap();
        assert_eq!(listed.map_or(vec![], |list| list.to_vec().unwrap()), packed);
        assert_eq!(built.capabilities() & CAP_PACKED != 0, !packed.is_empty());
        std::fs::remove_file(&segment).unwrap();
    }
}

#[test]
fn three_byte_tail_survives_partition_filter() {
    let dir = tempfile::tempdir().unwrap();
    let files = [b"xyz".to_vec(), b"ABCDxyz".to_vec(), b"ABxyzCD".to_vec()];
    let inputs = inputs(dir.path(), &files);
    let gram = u32::from_be_bytes(*b"\0xyz");
    let part = Kind::G3.partition(gram) as u16;
    let slice = Some(Slice::new(part, part + 1, 1).unwrap());
    for caps in [CAP_G3, CAP_G3 | CAP_G4] {
        let path = dir.path().join(format!("segment-{caps}"));
        build(&path, dir.path(), &inputs, &BuildOptions { caps, slice, ..Default::default() })
            .unwrap();
        let segment = Segment::open(&path).unwrap();
        let ids = segment.postings(Kind::G3, gram).unwrap().unwrap().to_vec().unwrap();
        assert_eq!(ids, [0, 1, 2]);
    }
}

#[test]
fn build_refuses_a_dangling_destination_before_creating_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let segment = dir.path().join("segment");
    let scratch = dir.path().join("scratch");
    let inputs = inputs(dir.path(), &[b"some file".to_vec()]);
    std::os::unix::fs::symlink("nowhere", &segment).unwrap();

    let result = build(&segment, &scratch, &inputs, &BuildOptions::default());
    assert!(matches!(result, Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read_link(&segment).unwrap(), Path::new("nowhere"));
    assert!(!scratch.exists());
}

#[test]
fn writer_refuses_a_dangling_destination() {
    let dir = tempfile::tempdir().unwrap();
    let segment = dir.path().join("segment");
    std::os::unix::fs::symlink("nowhere", &segment).unwrap();

    let result = SegmentWriter::create(&segment, CAP_ALL, None, 0);
    assert!(matches!(result, Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists));
    assert_eq!(std::fs::read_link(&segment).unwrap(), Path::new("nowhere"));
}

#[test]
fn failed_build_resumes_from_its_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut files = corpus(&mut rng);
    // Enough for a segment of several checkpoints, with directories in each.
    let any: Vec<u8> = (0..=255).collect();
    files.extend((0..6).map(|_| rng.bytes(500_000, &any)));
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let scratch = dir.path().join("s2-build-segment");
    let options = BuildOptions { workers: 2, run_bytes: 1 << 20, fan_in: 4, ..Default::default() };
    // A trailing slash stops the publish link after the segment is written.
    let blocked = dir.path().join("segment/");
    assert!(matches!(build(&blocked, dir.path(), &inputs, &options), Err(Error::Io(_))));
    assert!(scratch.join("checkpoint").exists());

    let manifest = std::fs::read_to_string(scratch.join("manifest")).unwrap();
    assert!(manifest.lines().count() > 3);
    // Runs from the previous scratch format must be refused.
    let fingerprint_and_runs = manifest.splitn(3, ' ').nth(2).unwrap();
    std::fs::write(scratch.join("manifest"), format!("s2-build 3 {fingerprint_and_runs}")).unwrap();
    assert!(matches!(build(&segment, dir.path(), &inputs, &options), Err(Error::Invalid(_))));
    assert!(!segment.exists());

    // What a kill can leave behind: a half-written run and a manifest line cut short.
    std::fs::write(scratch.join("manifest"), manifest + "run 99999 0 1").unwrap();
    std::fs::write(scratch.join("99999.tmp"), "half a run").unwrap();

    // Another slice or fan-in is another build: refused, and nothing is harmed.
    let slice = Some("0..8".parse().unwrap());
    for other in [BuildOptions { slice, ..options }, BuildOptions { fan_in: 2, ..options }] {
        assert!(matches!(build(&segment, dir.path(), &inputs, &other), Err(Error::Invalid(_))));
    }
    // Nor does a checkpoint pass for the state of other runs, or damaged.
    let checkpoint = std::fs::read(scratch.join("checkpoint")).unwrap();
    for at in [24, checkpoint.len() - 1] {
        let mut damaged = checkpoint.clone();
        damaged[at] ^= 1;
        std::fs::write(scratch.join("checkpoint"), damaged).unwrap();
        assert!(matches!(build(&segment, dir.path(), &inputs, &options), Err(Error::Invalid(_))));
    }
    std::fs::write(scratch.join("checkpoint"), checkpoint).unwrap();

    let run = scratch
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "run"))
        .unwrap();
    let run = OpenOptions::new().read(true).write(true).open(run).unwrap();
    let at = run.metadata().unwrap().len() - 1;
    let mut crc = [0];
    run.read_exact_at(&mut crc, at).unwrap();
    run.write_all_at(&[crc[0] ^ 1], at).unwrap();
    assert!(matches!(
        build(&segment, dir.path(), &inputs, &options),
        Err(Error::Io(err)) if err.kind() == std::io::ErrorKind::InvalidData
    ));
    run.write_all_at(&crc, at).unwrap();

    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert!(std::fs::read(&segment).unwrap() == reference(dir.path(), &files, CAP_ALL, None));
    assert!(!scratch.exists());
}

#[test]
fn spills_before_the_relative_file_id_wraps_and_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    let full = dir.path().join("full");
    let data = b"\xff\xff\xff\xffa\0b\0c\0d\0";
    std::fs::write(&empty, []).unwrap();
    std::fs::write(&full, data).unwrap();
    let inputs: Vec<_> = (0..4098)
        .map(|id| (1000 + id, if id < 4095 { empty.clone() } else { full.clone() }, Form::Raw))
        .collect();
    let segment = dir.path().join("segment");
    let options = BuildOptions { workers: 1, ..Default::default() };

    // A trailing slash stops publication so the completed runs stay.
    let blocked = dir.path().join("segment/");
    assert!(matches!(build(&blocked, dir.path(), &inputs, &options), Err(Error::Io(_))));
    let scratch = dir.path().join("s2-build-segment");
    let manifest = std::fs::read_to_string(scratch.join("manifest")).unwrap();
    let spans: Vec<_> = manifest
        .lines()
        .skip(1)
        .map(|row| {
            let mut fields = row.split_whitespace().skip(2);
            (fields.next().unwrap(), fields.next().unwrap())
        })
        .collect();
    assert_eq!(spans, [("0", "4096"), ("4096", "4098")]);

    build(&segment, dir.path(), &inputs, &options).unwrap();
    let mut files = vec![Vec::new(); 4095];
    files.extend([data.to_vec(), data.to_vec(), data.to_vec()]);
    assert_eq!(std::fs::read(&segment).unwrap(), reference(dir.path(), &files, CAP_ALL, None));
    assert!(!scratch.exists());
}

/// A restart after the segment was linked into place but before the scratch
/// directory was removed takes the segment only if it is the build's own.
#[test]
fn restart_after_publishing_checks_the_segment() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus(&mut Rng(0x0dd5_eed5_0dd5_eed5));
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let scratch = dir.path().join("s2-build-segment");
    // Without a size column, sizes must not count in the comparison.
    for caps in [CAP_ALL, CAP_G4] {
        let options = BuildOptions { workers: 2, caps, ..Default::default() };
        // A trailing slash leaves the finished segment in the scratch.
        let blocked = dir.path().join("segment/");
        assert!(matches!(build(&blocked, dir.path(), &inputs, &options), Err(Error::Io(_))));

        // Another segment of the same shape and size, with other catalog ids.
        let mut other = Builder::new(caps, None);
        for (i, data) in files.iter().enumerate() {
            other.add(2000 + i as u64, data).unwrap();
        }
        other.finish(&segment).unwrap();
        let Err(Error::Io(error)) = build(&segment, dir.path(), &inputs, &options) else {
            panic!("a foreign segment was taken for the build's own");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(scratch.join("manifest").exists() && scratch.join("segment.part").exists());

        // The build's own segment, linked as a publish interrupted right after.
        std::fs::remove_file(&segment).unwrap();
        std::fs::hard_link(scratch.join("segment.part"), &segment).unwrap();
        build(&segment, dir.path(), &inputs, &options).unwrap();
        assert!(std::fs::read(&segment).unwrap() == reference(dir.path(), &files, caps, None));
        assert!(!scratch.exists());
        std::fs::remove_file(&segment).unwrap();
    }
}

/// A published segment with a damaged postings byte is not taken for the
/// build's own, though its file table is right and no scratch directory is left.
#[test]
fn damaged_published_segment_is_refused_without_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus(&mut Rng(0x0dd5_eed5_0dd5_eed5));
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let options = BuildOptions { workers: 2, caps: CAP_ALL, ..Default::default() };
    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert!(!dir.path().join("s2-build-segment").exists());
    build(&segment, dir.path(), &inputs, &options).unwrap();

    let reader = Segment::open(&segment).unwrap();
    let section = reader.sections()[0].unwrap();
    drop(reader);
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes[section.offset] ^= 1;
    std::fs::write(&segment, bytes).unwrap();
    let Err(Error::Io(error)) = build(&segment, dir.path(), &inputs, &options) else {
        panic!("a damaged segment was taken for the build's own");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
}

/// A build stopped while deleting its scratch directory, after publishing,
/// takes the segment up again at every step of the way.
#[test]
fn half_deleted_scratch_is_finished_by_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus(&mut Rng(0x5eed_9a7e));
    let inputs = inputs(dir.path(), &files);
    let segment = dir.path().join("segment");
    let scratch = dir.path().join("s2-build-segment");
    let options = BuildOptions { workers: 2, caps: CAP_G4, ..Default::default() };
    let expected = reference(dir.path(), &files, CAP_G4, None);
    // All but the manifest and the file table, all but the manifest, an
    // empty directory, none.
    for kept in [&["manifest", "files"][..], &["manifest"], &[], &["gone"]] {
        // A trailing slash leaves the finished segment in the scratch.
        let blocked = dir.path().join("segment/");
        assert!(matches!(build(&blocked, dir.path(), &inputs, &options), Err(Error::Io(_))));
        std::fs::hard_link(scratch.join("segment.part"), &segment).unwrap();
        for entry in std::fs::read_dir(&scratch).unwrap() {
            let entry = entry.unwrap();
            if !kept.iter().any(|name| entry.file_name() == *name) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        if kept == ["gone"] {
            std::fs::remove_dir(&scratch).unwrap();
        }
        build(&segment, dir.path(), &inputs, &options).unwrap();
        assert!(std::fs::read(&segment).unwrap() == expected, "{kept:?}");
        assert!(!scratch.exists(), "{kept:?}");

        // Another segment with the same catalog ids is refused once the
        // inputs are read again.
        let mut other = Builder::new(CAP_G4, None);
        for (i, data) in files.iter().rev().enumerate() {
            other.add(1000 + i as u64, data).unwrap();
        }
        std::fs::remove_file(&segment).unwrap();
        other.finish(&segment).unwrap();
        std::fs::create_dir(&scratch).unwrap();
        let Err(Error::Io(error)) = build(&segment, dir.path(), &inputs, &options) else {
            panic!("a foreign segment was taken for the build's own");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        std::fs::remove_dir_all(&scratch).unwrap();
        std::fs::remove_file(&segment).unwrap();
    }

    // A directory by that name that holds something else is kept.
    build(&segment, dir.path(), &inputs, &options).unwrap();
    std::fs::create_dir(&scratch).unwrap();
    std::fs::write(scratch.join("notes"), "keep me").unwrap();
    let Err(Error::Io(error)) = build(&segment, dir.path(), &inputs, &options) else {
        panic!("a directory holding something else was taken");
    };
    assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(scratch.join("notes")).unwrap(), b"keep me");
}

/// A directory that is not the build's own is never emptied or removed.
#[test]
fn foreign_scratch_directory_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = inputs(dir.path(), &[b"some file".to_vec()]);
    let taken = dir.path().join("s2-build-segment");
    std::fs::create_dir(&taken).unwrap();
    std::fs::write(taken.join("notes"), "keep me").unwrap();
    let result = build(&dir.path().join("segment"), dir.path(), &inputs, &BuildOptions::default());
    assert!(matches!(result, Err(Error::Invalid(_))));
    assert_eq!(std::fs::read(taken.join("notes")).unwrap(), b"keep me");
}

#[test]
fn build_directory_is_locked() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = inputs(dir.path(), &[b"some file".to_vec()]);
    let segment = dir.path().join("segment");
    let own = dir.path().join("s2-build-segment");
    std::fs::create_dir(&own).unwrap();
    // Another build at work in the same directory holds this lock.
    let other = std::fs::File::open(&own).unwrap();
    other.lock().unwrap();
    let result = build(&segment, dir.path(), &inputs, &BuildOptions::default());
    assert!(matches!(result, Err(Error::Invalid(_))) && own.exists());
    drop(other);
    build(&segment, dir.path(), &inputs, &BuildOptions::default()).unwrap();
}

#[test]
fn writer_resumes_from_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![FileEntry { catalog_id: 7, size: 1, sha256: [3; 32] }; 40];
    let slice = Some(Slice::new(0, 4000, 1).unwrap());
    let ids = |gram: u32| -> Vec<u32> { (gram % 7..40).step_by(1 + gram as usize % 5).collect() };
    let lists: Vec<(Kind, u32)> = Kind::ALL
        .into_iter()
        .flat_map(|kind| (0..3000).map(move |i| (kind, i * 5000 + i % 3)))
        .collect();

    let straight = dir.path().join("straight");
    let mut writer = SegmentWriter::create(&straight, CAP_ALL, slice, 40).unwrap();
    lists.iter().for_each(|&(kind, gram)| writer.push(kind, gram, &ids(gram)).unwrap());
    writer.finish(files.clone()).unwrap();
    let expected = std::fs::read(&straight).unwrap();

    // Stop in the middle of a directory block, between kinds, and at both ends.
    for stop in [0, 1, 1234, 3000, 7777, 9000] {
        let path = dir.path().join(format!("resumed{stop}"));
        let parts = dir.path().join(format!("parts{stop}"));
        std::fs::create_dir(&parts).unwrap();
        let mut writer = SegmentWriter::create_in(&parts, &path, CAP_ALL, slice, 40).unwrap();
        lists[..stop].iter().for_each(|&(kind, gram)| writer.push(kind, gram, &ids(gram)).unwrap());
        let checkpoint = writer.checkpoint().unwrap();
        // Work after the checkpoint is lost in the crash.
        lists[stop..].iter().take(500).for_each(|&(k, gram)| writer.push(k, gram, &[0]).unwrap());
        assert!(writer.written() > 0);
        drop(writer);

        assert!(SegmentWriter::resume(&parts, &path, &checkpoint[..checkpoint.len() - 8]).is_err());
        let mut writer = SegmentWriter::resume(&parts, &path, &checkpoint).unwrap();
        lists[stop..].iter().for_each(|&(kind, gram)| writer.push(kind, gram, &ids(gram)).unwrap());
        writer.finish(files.clone()).unwrap();
        assert!(std::fs::read(&path).unwrap() == expected, "stopped after {stop} lists");
        assert_eq!(parts.read_dir().unwrap().count(), 0, "temporary files are removed");
    }
}

#[test]
fn writer_detects_corrupt_parts_at_resume_and_finish() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![FileEntry { catalog_id: 7, size: 1, sha256: [3; 32] }; 4];

    // Corrupting the postings or spooled directory before finish is caught before publishing.
    for part_name in ["segment.part", "spool.part"] {
        let path = dir.path().join(format!("seg-{part_name}"));
        let parts = dir.path().join(format!("parts-{part_name}"));
        std::fs::create_dir(&parts).unwrap();
        let mut writer = SegmentWriter::create_in(&parts, &path, CAP_ALL, None, 4).unwrap();
        writer.push(Kind::G4, 1, &[0, 1]).unwrap();
        writer.push(Kind::W4, 2, &[2, 3]).unwrap();
        // Flush buffers to disk via checkpoint so the part files hold real bytes.
        writer.checkpoint().unwrap();

        let target = parts.join(part_name);
        let file = OpenOptions::new().read(true).write(true).open(&target).unwrap();
        let at = file.metadata().unwrap().len() - 1;
        let mut byte = [0];
        file.read_exact_at(&mut byte, at).unwrap();
        file.write_all_at(&[byte[0] ^ 1], at).unwrap();
        drop(file);

        assert!(matches!(writer.finish(files.clone()), Err(Error::Checksum(_))), "{part_name}");
        assert!(!path.exists(), "{part_name}: corrupt segment must not be published");
    }

    // Corrupting either a completed section or the current partial section is caught at resume.
    let path = dir.path().join("seg-resume");
    let parts = dir.path().join("parts-resume");
    std::fs::create_dir(&parts).unwrap();
    let mut writer = SegmentWriter::create_in(&parts, &path, CAP_ALL, None, 4).unwrap();
    writer.push(Kind::G4, 1, &[0, 1]).unwrap();
    writer.push(Kind::W4, 2, &[2, 3]).unwrap();
    let checkpoint = writer.checkpoint().unwrap();
    drop(writer);

    for (part_name, offset_from_end) in
        [("segment.part", 1), ("segment.part", 5), ("spool.part", 1)]
    {
        let target = parts.join(part_name);
        let file = OpenOptions::new().read(true).write(true).open(&target).unwrap();
        let at = file.metadata().unwrap().len() - offset_from_end;
        let mut byte = [0];
        file.read_exact_at(&mut byte, at).unwrap();
        file.write_all_at(&[byte[0] ^ 1], at).unwrap();
        assert!(matches!(
            SegmentWriter::resume(&parts, &path, &checkpoint),
            Err(Error::Checksum(_))
        ));
        file.write_all_at(&byte, at).unwrap();
    }

    let writer = SegmentWriter::resume(&parts, &path, &checkpoint).unwrap();
    writer.finish(files).unwrap();
    Segment::open(&path).unwrap().verify().unwrap();
}

#[test]
fn slice_is_recorded_and_enforced() {
    assert_eq!("0..16".parse::<Slice>().unwrap().to_string(), "0..16/1");
    // The end is cut back to the last partition taken, so equal slices compare equal.
    assert_eq!("5..4096/256".parse::<Slice>().unwrap().to_string(), "5..3846/256");
    assert_eq!(Slice::new(9, 200, 500).unwrap(), Slice::new(9, 10, 1).unwrap());
    for bad in ["", "7", "3..3", "0..4097", "0..8/0", "0..4096", "0..4096/1", "a..b", "-1..4"] {
        assert!(bad.parse::<Slice>().is_err(), "{bad:?}");
    }
    // g3 grams have 24 bits, so their partition is their top 12 bits too.
    let slice: Slice = "256..272".parse().unwrap();
    assert!(slice.contains(Kind::G4, 0x1000_0000) && slice.contains(Kind::G4, 0x10ff_ffff));
    assert!(!slice.contains(Kind::G4, 0x0fff_ffff) && !slice.contains(Kind::G4, 0x1100_0000));
    assert!(slice.contains(Kind::G3, 0x10_0000) && !slice.contains(Kind::G3, 0x11_0000));

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut builder = Builder::new(CAP_ALL, Some(slice));
    builder.add(1, b"\x10\x00\x00\x01 and \x11\x00\x00\x01").unwrap();
    builder.finish(&path).unwrap();
    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    assert_eq!(segment.slice(), Some(slice));
    assert_eq!(segment.capabilities(), CAP_ALL | CAP_SLICE);
    let lookup = |gram| segment.postings(Kind::G4, gram).map(|list| list.is_some());
    assert!(matches!(lookup(0x1000_0001), Ok(true)));
    assert!(matches!(lookup(0x1000_0002), Ok(false)));
    // Neither present nor absent: the segment does not know.
    assert!(matches!(lookup(0x1100_0001), Err(Error::OutsideSlice)));
    let mut cursor = segment.cursor(Kind::G4).unwrap();
    while let Some((gram, _)) = cursor.next().unwrap() {
        assert!(slice.contains(Kind::G4, gram));
    }

    // The slice is the last section. Bounds no writer produces are refused,
    // even ones that mean the same slice.
    let good = std::fs::read(&path).unwrap();
    let at = good.len() - 8 - 6;
    assert_eq!(good[at..at + 6], [0, 1, 16, 1, 1, 0]);
    for bounds in [[0u8, 1, 16, 1, 0, 0], [0, 1, 0, 1, 1, 0], [0, 1, 16, 1, 16, 0]] {
        let mut bytes = good.clone();
        bytes[at..at + 6].copy_from_slice(&bounds);
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(Segment::open(&path), Err(Error::Corrupt(_))), "{bounds:?}");
    }

    let other = dir.path().join("other");
    let mut writer = SegmentWriter::create(&other, CAP_ALL, Some(slice), 1).unwrap();
    assert!(matches!(writer.push(Kind::G4, 0x1100_0001, &[0]), Err(Error::OutsideSlice)));
}

#[test]
fn all_capability_mixes_equal_reference() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let any: Vec<u8> = (0..=255).collect();
    let mut files = vec![
        Vec::new(),
        b"a".to_vec(),
        b"ab".to_vec(),
        b"xyz".to_vec(),
        rng.bytes(500, b"\0\xff"),
        rng.bytes(600, b"A\0B\0"),
        rng.bytes(1500, &any),
    ];
    // Span a 4 MiB chunk cut with distinct tail bytes.
    const CHUNK: usize = 4 << 20;
    let mut big = rng.bytes(CHUNK + 3, b"\0\xff");
    big[CHUNK - 2..CHUNK + 1].copy_from_slice(b"abc");
    big[CHUNK..].copy_from_slice(b"xyz");
    files.push(big);

    let inputs = inputs(dir.path(), &files);
    let mixes = [
        CAP_G3,
        CAP_G4,
        CAP_G3 | CAP_G4,
        CAP_G3 | CAP_W4,
        CAP_G4 | CAP_W4,
        CAP_G3 | CAP_G4 | CAP_W4,
        CAP_ALL,
    ];
    let slices = [None, Some("1..4096/7".parse().unwrap()), Some("4095..4096".parse().unwrap())];
    for caps in mixes {
        for slice in slices {
            let expected = reference(dir.path(), &files, caps, slice);
            let segment = dir.path().join("seg");
            let options = BuildOptions {
                caps,
                slice,
                workers: 2,
                run_bytes: 1 << 16,
                fan_in: 3,
                ..Default::default()
            };
            build(&segment, dir.path(), &inputs, &options).unwrap();
            assert!(std::fs::read(&segment).unwrap() == expected, "caps {caps} slice {slice:?}");
            std::fs::remove_file(&segment).unwrap();
        }
    }
}

/// Resuming takes the writer's state on trust, so the checkpoint carries a
/// CRC: a damaged directory offset would otherwise publish wrong lists.
#[test]
fn writer_refuses_a_damaged_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut writer = SegmentWriter::create_in(dir.path(), &path, CAP_ALL, None, 2).unwrap();
    for (gram, id) in [(0, 0), (1, 1), (2, 0)] {
        writer.push(Kind::G4, gram, &[id]).unwrap();
    }
    let mut checkpoint = writer.checkpoint().unwrap();
    drop(writer);
    assert!(checkpoint.len() > 56 * 8);
    checkpoint[55 * 8] ^= 2;
    assert!(matches!(
        SegmentWriter::resume(dir.path(), &path, &checkpoint),
        Err(Error::Invalid(_))
    ));
}

/// A merge worker that fails must fail the build, whichever partition it
/// held and however many workers wait for more.
#[test]
fn corrupt_run_frame_fails_the_merge() {
    let dir = tempfile::tempdir().unwrap();
    // Partition zero alone needs more than one frame, even with one id per gram.
    let grams = (0u32..70_000).chain((1 << 20)..(1 << 20) + 256);
    let data: Vec<_> = grams.flat_map(u32::to_be_bytes).collect();
    let inputs = inputs(dir.path(), &[data]);
    let segment = dir.path().join("segment");
    let scratch = dir.path().join("s2-build-segment");
    let options = BuildOptions {
        workers: 1,
        caps: CAP_G4,
        slice: Some("0..4".parse().unwrap()),
        ..Default::default()
    };
    // A trailing slash stops the publish link and keeps the run and checkpoint.
    let blocked = dir.path().join("segment/");
    let Err(Error::Io(error)) = build(&blocked, dir.path(), &inputs, &options) else {
        panic!("expected a publish error");
    };
    assert_eq!(error.kind(), ErrorKind::NotFound);

    let run = OpenOptions::new().read(true).write(true).open(scratch.join("0.run")).unwrap();
    let data = std::fs::read(scratch.join("0.run")).unwrap();
    let word = |at: usize| u32::from_le_bytes(data[at..at + 4].try_into().unwrap());
    let header = 16;
    let mut frames = Vec::new();
    let mut at = 0;
    while word(at) != u32::MAX {
        let start = at + header;
        at = start + word(at + 8) as usize;
        frames.push(start..at);
    }
    assert_eq!(word(frames[1].start - header), 0, "expected a continuation frame");

    for workers in [1, 2, 4] {
        for frame in &frames {
            // Zstd ignores bit 4 of its frame descriptor. The run checksum must
            // also catch damage that leaves the decompressed bytes unchanged.
            for (at, bit) in [
                (frame.start + 4, 0x10),
                (frame.start + frame.len() / 2, 1),
                (frame.end - 1, 1),
                (frame.start - 1, 1),
            ] {
                run.write_all_at(&[data[at] ^ bit], at as u64).unwrap();
                let (inputs, output, scratch_root) =
                    (inputs.clone(), segment.clone(), dir.path().to_owned());
                let options = BuildOptions { workers, ..options };
                let (done, result) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    done.send(build(&output, &scratch_root, &inputs, &options))
                });
                let result = result.recv_timeout(std::time::Duration::from_secs(60));
                assert!(!segment.exists(), "{workers} workers, byte {at}: published");
                assert!(
                    matches!(result, Ok(Err(Error::Io(ref error)))
                        if error.kind() == std::io::ErrorKind::InvalidData
                            && error.to_string() == "corrupt run file"),
                    "{workers} workers, byte {at}: {result:?}"
                );
                run.write_all_at(&[data[at]], at as u64).unwrap();
            }
        }
    }
    build(&segment, dir.path(), &inputs, &options).unwrap();
    Segment::open(&segment).unwrap().verify().unwrap();
}
