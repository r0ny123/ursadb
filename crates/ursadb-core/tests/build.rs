//! Builds and compactions that are stopped, disturbed or misused.

mod common;

use common::*;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use ursadb_core::{build, compact, BuildOptions, Chunking, Error, Form, Query, Segment};

/// Too little memory for all files at once.
fn little() -> BuildOptions {
    BuildOptions { workers: 2, memory: 1, ..Default::default() }
}

fn corpus() -> Corpus {
    let mut rng = Rng(21);
    let mut files = small_files(&mut rng);
    files.extend((0..3).map(|nth| rng.bytes((2 << 20) + nth)));
    // Each block of this fills a piece: hardly any of its values repeat.
    files.push(rng.text(9 << 20, b"abcdefghijklmnopqrstuvwxyz"));
    Corpus::new(files)
}

fn queries(files: &[Vec<u8>]) -> Vec<Query> {
    let mut rng = Rng(22);
    (0..100).map(|_| lit(&some_literal(&mut rng, files))).collect()
}

/// The catalog ids and sizes of a segment's files.
fn files(segment: &Segment) -> BTreeSet<(u64, u64)> {
    let file = |file| segment.file(file).map(|file| (file.catalog_id, file.size));
    let files: BTreeSet<_> = (0..segment.file_count()).map(|nth| file(nth).unwrap()).collect();
    assert_eq!(files.len(), segment.file_count() as usize);
    files
}

fn is_exists<T>(result: ursadb_core::Result<T>) -> bool {
    matches!(result, Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists)
}

fn is_invalid<T>(result: ursadb_core::Result<T>) -> bool {
    matches!(result, Err(Error::Invalid(_)))
}

/// Whether it is refused to go on from this piece.
fn is_refused<T>(result: ursadb_core::Result<T>, piece: &str) -> bool {
    let refused = format!("{piece}.piece: belongs to another build");
    matches!(result, Err(error) if error.to_string().contains(&refused))
}

/// Builds all but the link into place, which a trailing slash stops.
fn build_unpublished(corpus: &Corpus, options: &BuildOptions) {
    let blocked = corpus.path("segment/");
    let result = build(&blocked, corpus.dir.path(), &corpus.inputs, options);
    assert!(matches!(result, Err(Error::Io(_))));
}

#[test]
fn a_stopped_build_carries_on_from_its_pieces() {
    let corpus = corpus();
    let queries = queries(&corpus.files);
    let (segment, dir) = (corpus.path("segment"), corpus.dir.path());
    let scratch = corpus.path("s2-build-segment");
    let chunking = Some(Chunking::default());
    for options in [little(), BuildOptions { chunking, ..little() }] {
        let whole = corpus.build("whole", &options);
        build_unpublished(&corpus, &options);
        let piece = |nth: usize| scratch.join(format!("{nth}.piece"));
        // Not every build takes as many.
        let pieces = || (0..).find(|&nth| !piece(nth).exists()).unwrap();
        let count = pieces();
        assert!(count > 3, "{count} pieces");

        // Another way to build, and other files, are another build.
        let other = Chunking::with_average(8192).ok();
        let other = BuildOptions { chunking: other, ..options };
        assert!(is_refused(build(&segment, dir, &corpus.inputs, &other), "0"));
        assert!(is_refused(build(&segment, dir, &corpus.inputs[1..], &options), "0"));
        // Files that a lost piece had the start of are not taken as whole.
        for lost in [0, 1, count - 2] {
            fs::rename(piece(lost), corpus.path("lost")).unwrap();
            assert!(is_refused(build(&segment, dir, &corpus.inputs, &options), ""), "{lost}");
            fs::copy(piece(count - 1), piece(lost)).unwrap();
            assert!(is_refused(build(&segment, dir, &corpus.inputs, &options), ""), "{lost}");
            fs::rename(corpus.path("lost"), piece(lost)).unwrap();
        }
        // So is a piece that an older version left.
        let good = fs::read(piece(1)).unwrap();
        let mut bad = good.clone();
        bad[8] -= 1;
        fs::write(piece(1), &bad).unwrap();
        assert!(is_refused(build(&segment, dir, &corpus.inputs, &options), "1"));
        bad[8] += 1;
        // Damage in a piece is found when it is merged.
        bad[good.len() / 3] ^= 4;
        fs::write(piece(1), bad).unwrap();
        let result = build(&segment, dir, &corpus.inputs, &options);
        assert!(matches!(result, Err(Error::Checksum(_))));
        fs::write(piece(1), good).unwrap();

        // Stopped anywhere before that, with half of the next piece written.
        let keep: [fn(usize) -> usize; 4] = [|all| all, |all| all - 1, |all| all / 2, |_| 0];
        for keep in keep {
            let count = pieces();
            let kept = keep(count);
            (kept..count).for_each(|nth| fs::remove_file(piece(nth)).unwrap_or_default());
            fs::write(scratch.join("piece.tmp"), "half a piece").unwrap();
            fs::write(scratch.join("segment"), "half a segment").unwrap();
            let stats = build(&segment, dir, &corpus.inputs, &options).unwrap();
            assert!(!scratch.exists());
            assert!(kept < count || stats.pieces == count, "a piece without files");
            let found = Segment::open(&segment).unwrap();
            found.verify().unwrap();
            for query in &queries {
                let lost =
                    corpus.direct(query).into_iter().find(|id| !ids(&[&found], query).contains(id));
                assert_eq!(lost, None, "{kept} pieces: {query:?}");
            }
            assert!(files(&found) == files(&whole));
            fs::remove_file(&segment).unwrap();
            build_unpublished(&corpus, &options);
        }
        fs::remove_dir_all(&scratch).unwrap();
        fs::remove_file(corpus.path("whole")).unwrap();
    }
}

#[test]
fn a_file_that_changed_is_another_build() {
    let corpus = corpus();
    build_unpublished(&corpus, &little());
    let path = &corpus.inputs[5].1;
    fs::write(path, "something else").unwrap();
    let build = |inputs: &_| build(&corpus.path("segment"), corpus.dir.path(), inputs, &little());
    assert!(is_refused(build(&corpus.inputs), "0"));
    // Those that are gone fail the build, all by name.
    fs::remove_dir_all(corpus.path("s2-build-segment")).unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_file(&corpus.inputs[7].1).unwrap();
    fs::create_dir(&corpus.inputs[7].1).unwrap();
    let error = build(&corpus.inputs).unwrap_err().to_string();
    let lines: Vec<_> = error.lines().collect();
    assert!(lines[0].contains("file5: No such file"), "{error}");
    assert!(lines[1].contains("file7: not a regular file") && lines.len() == 2, "{error}");
    // Also one that only fails when it is read, and nothing is left behind.
    fs::write(path, "no frame").unwrap();
    let stored = (5, path.clone(), Form::Zstd);
    let error = build(&[stored]).unwrap_err().to_string();
    assert!(error.contains("file5: not a checksummed zstd frame"), "{error}");
    assert!(!corpus.path("s2-build-segment").exists());
}

/// A run stopped after the segment was put in place only has to tidy up.
#[test]
fn a_segment_in_place_is_only_taken_if_it_is_the_right_one() {
    let corpus = Corpus::new(small_files(&mut Rng(23)));
    let (segment, dir) = (corpus.path("segment"), corpus.dir.path());
    let options = BuildOptions { workers: 2, ..Default::default() };
    let parts = [
        build_part(dir, "a", &corpus.inputs[..20], &options),
        build_part(dir, "b", &corpus.inputs[20..], &options),
    ];
    let compacted = corpus.path("compacted");
    let makers: [(&str, _, &dyn Fn() -> ursadb_core::Result<()>); 2] = [
        ("s2-build-segment", &segment, &|| {
            build(&segment, dir, &corpus.inputs, &options).map(drop)
        }),
        ("s2-compact-compacted", &compacted, &|| compact(&compacted, dir, &parts, 2)),
    ];
    for (scratch, segment, make) in makers {
        let scratch = corpus.path(scratch);
        make().unwrap();
        let good = fs::read(segment).unwrap();
        make().unwrap();
        for left in [&["segment", "piece.tmp", "0.piece"][..], &["segment"], &[]] {
            fs::create_dir(&scratch).unwrap();
            left.iter().for_each(|name| fs::write(scratch.join(name), "left behind").unwrap());
            make().unwrap();
            assert!(!scratch.exists() && fs::read(segment).unwrap() == good);
        }
        // Damaged, someone else's, or no more than a link to nowhere.
        let mut bad = good.clone();
        bad[good.len() / 2] ^= 1;
        for bytes in [bad, fs::read(corpus.path("a")).unwrap(), b"notes".to_vec()] {
            fs::remove_file(segment).unwrap();
            fs::write(segment, &bytes).unwrap();
            let error = make().unwrap_err();
            assert!(error.to_string().starts_with(segment.to_str().unwrap()), "{error}");
            assert!(is_exists(Err::<(), _>(error)));
            assert!(fs::read(segment).unwrap() == bytes);
        }
        fs::remove_file(segment).unwrap();
        symlink("nowhere", segment).unwrap();
        assert!(is_exists(make()) && !scratch.exists());
        fs::remove_file(segment).unwrap();

        // A directory that has something else in it, is not one, or is in
        // use, is left as it is.
        fs::create_dir(&scratch).unwrap();
        fs::write(scratch.join("notes"), "keep me").unwrap();
        assert!(is_invalid(make()));
        let elsewhere = corpus.path("elsewhere");
        fs::rename(&scratch, &elsewhere).unwrap();
        fs::rename(elsewhere.join("notes"), elsewhere.join("segment")).unwrap();
        symlink(&elsewhere, &scratch).unwrap();
        assert!(is_invalid(make()));
        assert_eq!(fs::read(elsewhere.join("segment")).unwrap(), b"keep me");
        fs::remove_file(&scratch).unwrap();
        fs::rename(&elsewhere, &scratch).unwrap();
        let other = fs::File::open(&scratch).unwrap();
        other.lock().unwrap();
        assert!(is_invalid(make()) && scratch.join("segment").exists());
        drop(other);
        make().unwrap();
        assert!(!scratch.exists());
    }
}

#[test]
fn compaction_keeps_all_files_and_refuses_what_does_not_fit() {
    let corpus = Corpus::new(small_files(&mut Rng(24)));
    let dir = corpus.dir.path();
    let options = BuildOptions::default();
    let chunked = |min, avg, max, window| BuildOptions {
        chunking: Chunking::new(min, avg, max, window).ok(),
        ..Default::default()
    };
    let part = |name: &str, options| build_part(dir, name, &corpus.inputs[..30], &options);
    let tail = build_part(dir, "tail", &corpus.inputs[30..], &options);
    let output = corpus.path("output");
    compact(&output, dir, &[tail, part("plain", options)], 3).unwrap();
    let merged = Segment::open(&output).unwrap();
    assert!(files(&merged) == files(&corpus.build("whole", &options)));
    fs::remove_file(&output).unwrap();

    // An input has to stay in place, and what does not is named.
    let gone = build_part(dir, "gone", &corpus.inputs[30..], &options);
    fs::remove_file(corpus.path("gone")).unwrap();
    let error = compact(&output, dir, &[gone], 1).unwrap_err().to_string();
    assert!(error.starts_with(corpus.path("gone").to_str().unwrap()), "{error}");

    assert!(is_invalid(compact(&output, dir, &[], 1)));
    let open = |name: &str| Segment::open(&corpus.path(name)).unwrap();
    part("chunked", chunked(16, 32, 64, 8));
    assert!(is_invalid(compact(&output, dir, &[open("plain"), open("chunked")], 1)));
    for (nth, (min, avg, max, window)) in
        [(17, 32, 64, 8), (16, 33, 64, 8), (16, 32, 65, 8), (16, 32, 64, 9)].into_iter().enumerate()
    {
        let other = part(&format!("other{nth}"), chunked(min, avg, max, window));
        assert!(is_invalid(compact(&output, dir, &[open("chunked"), other], 1)));
    }
    assert!(!output.exists() && !corpus.path("s2-compact-output").exists());
}
