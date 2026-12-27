//! What segments answer, against direct search in the files.

mod common;

use common::*;
use std::collections::{BTreeMap, BTreeSet};
use ursadb_core::{build, compact, BuildOptions, Chunking, Form, Kernels, Query, Segment};

fn options(workers: usize) -> BuildOptions {
    BuildOptions { workers, ..Default::default() }
}

/// Every three and four bytes of plain files are listed with the files that
/// have them and no other, and so are values that no file has. Only what
/// starts or ends with zeros may also be found where a file or a unit has the
/// rest of it at its start or end: two zeros seem to be before and behind.
fn check_every_value(corpus: &Corpus, segment: &Segment) {
    let mut values: BTreeMap<Vec<u8>, BTreeSet<u64>> = BTreeMap::new();
    let mut rng = Rng(77);
    for (id, data) in (100..).zip(&corpus.files) {
        for value in data.windows(4).chain(data.windows(3)) {
            values.entry(value.to_vec()).or_default().insert(id);
            if rng.below(8) == 0 {
                let mut other = value.to_vec();
                other[rng.below(value.len())] ^= 1 << rng.below(8);
                values.entry(other).or_default();
            }
        }
    }
    assert!(values.len() > 30_000, "{}", values.len());
    for (value, files) in values {
        let found = ids(&[segment], &lit(&value));
        if value[0] != 0 && value.last() != Some(&0) {
            assert!(found.iter().eq(&files), "{value:x?}: {found:?}, not {files:?}");
            continue;
        }
        assert!(files.iter().all(|id| found.contains(id)), "{value:x?}: {found:?}, not {files:?}");
        for id in found.iter().filter(|_| segment.units().is_none()) {
            let data = &corpus.files[*id as usize - 100];
            let padded = [&[0, 0], &data[..], &[0, 0]].concat();
            assert!(contains(&padded, &value), "{value:x?} is not in file {id}");
        }
    }
}

#[test]
fn values_are_listed_with_exactly_the_files_that_have_them() {
    let corpus = Corpus::new(small_files(&mut Rng(1)));
    for large in [false, true] {
        for chunking in [None, Some(Chunking::new(15, 32, 96, 16).unwrap())] {
            let options = BuildOptions { large, chunking, ..options(3) };
            let name = format!("{large}{}", chunking.is_some());
            check_every_value(&corpus, &corpus.build(&name, &options));
        }
    }
    let corpus = Corpus::new(files_of_long_rows(&mut Rng(2)));
    let segment = corpus.build("sorted", &BuildOptions { large: true, ..options(3) });
    check_every_value(&corpus, &segment);
}

/// Four wide characters are looked up as such: a file that has the same
/// bytes four at a time, but not the text, is left out.
#[test]
fn wide_text_is_told_from_its_halves() {
    let halves = [wide(b"ab"), b"--".to_vec(), wide(b"bc"), b"--".to_vec(), wide(b"cd")].concat();
    let odd = [b"\0\0b\0c\0".as_slice(), &halves, b"a\0b\0c\0\0"].concat();
    let corpus = Corpus::new(vec![wide(b"abcd"), odd, [b"\xff".to_vec(), wide(b"abcd")].concat()]);
    let segment = corpus.build("segment", &options(1));
    assert_eq!(ids(&[&segment], &lit(&wide(b"abcd"))), [100, 102]);
}

/// Every string of up to six of these bytes, which are the ones that rank
/// highest and lowest, as a file and as a query. The same row stands for
/// several places in many of them, and what one place knows of its
/// neighbours is not true of the other.
#[test]
fn a_string_is_found_in_itself() {
    let strings = (3..=6).flat_map(|len| {
        (0..3usize.pow(len)).map(move |nth| {
            (0..len).map(|at| [0, 1, 0xff][nth / 3usize.pow(at) % 3]).collect::<Vec<u8>>()
        })
    });
    let corpus = Corpus::new(strings.collect());
    for (name, large) in [("large", true), ("small", false)] {
        let segment = corpus.build(name, &BuildOptions { large, ..options(2) });
        for string in &corpus.files {
            let (query, found) = (lit(string), ids(&[&segment], &lit(string)));
            let direct = corpus.direct(&query);
            assert!(direct.iter().all(|id| found.contains(id)), "{name} {string:x?}");
            if string.len() <= 4 && string[0] != 0 && string.last() != Some(&0) {
                assert_eq!(found, direct, "{name} {string:x?}");
            }
        }
    }
}

/// Where a packed file ends, zeros and all.
#[test]
fn the_end_of_a_packed_file_is_found() {
    let mut rng = Rng(12);
    let mut files = Vec::new();
    // A block has 256 bytes of the next 1 MiB.
    for end in [&[0, 0, 1][..], &[0, 1, 0], &[1, 0, 0], &[0, 0, 0], &[7, 0, 0, 0, 0]] {
        for len in [1 << 20, (8 << 20) + 255, (8 << 20) + 256, (8 << 20) + 257] {
            files.push([&rng.bytes(len - end.len())[..], end].concat());
        }
    }
    let corpus = Corpus::new(files);
    let segment = corpus.build("segment", &options(3));
    // The longest have two.
    assert!(segment.tile_count() as usize > corpus.files.len(), "{}", segment.tile_count());
    for file in &corpus.files {
        for len in 3..9 {
            let query = lit(&file[file.len() - len..]);
            let (found, direct) = (ids(&[&segment], &query), corpus.direct(&query));
            assert!(direct.iter().all(|id| found.contains(id)), "{query:?}: {found:?} {direct:?}");
        }
    }
}

/// What lies across the places where reads and tiles of packed files meet is
/// found, also if there are more tiles than a word has bits.
#[test]
fn packed_files_have_no_seams() {
    let mut rng = Rng(15);
    let mut files = vec![rng.bytes((8 << 20) + 300)];
    files.extend((0..66).map(|_| rng.bytes(1 << 20)));
    let corpus = Corpus::new(files);
    let (first, others) = corpus.inputs.split_at(1);
    let part = |name, inputs| build_part(corpus.dir.path(), name, inputs, &options(2));
    let parts = [part("first", first), part("others", others)];
    assert_eq!(parts.each_ref().map(Segment::tile_count), [2, 66]);
    compact(&corpus.path("merged"), corpus.dir.path(), &parts, 2).unwrap();
    let merged = Segment::open(&corpus.path("merged")).unwrap();
    for (id, file) in (100..).zip(&corpus.files) {
        for edge in (0..=file.len()).step_by(1 << 20) {
            for _ in 0..40 {
                let len = 32 + rng.below(600);
                let start = (edge + rng.below(300)).saturating_sub(len).min(file.len() - len);
                let query = lit(&file[start..start + len]);
                assert_eq!(ids(&[&merged], &query), [id], "{len} bytes at {start}");
            }
        }
    }
}

/// Of a file that is cut again and again the last part comes behind smaller
/// ones that were read in the meantime, whose ids are higher than its own.
#[test]
fn the_end_of_a_file_that_was_cut_is_found() {
    let mut rng = Rng(14);
    // All in one row, which is long and has both bytes around it.
    let end: Vec<_> = (0..4000).flat_map(|_| [rng.bytes(1)[0], b'x', 1, b'y']).collect();
    let mut files = vec![end; 6];
    for (file, len) in files.iter_mut().zip([10 << 20, 2 << 20]) {
        file.splice(0..0, rng.text(len, b"abcdefghijklmnop"));
    }
    let corpus = Corpus::new(files);
    let options = BuildOptions { memory: 1, large: true, ..options(2) };
    let path = corpus.path("segment");
    let stats = build(&path, corpus.dir.path(), &corpus.inputs, &options).unwrap();
    assert!(stats.pieces > 3, "{}", stats.pieces);
    let segment = Segment::open(&path).unwrap();
    for literal in corpus.files[5].windows(5).step_by(64) {
        assert_eq!(ids(&[&segment], &lit(literal)), corpus.direct(&lit(literal)), "{literal:x?}");
    }
}

/// Every way to get to a segment of these files.
fn segments(corpus: &Corpus) -> Vec<(&'static str, Segment)> {
    let chunking = Chunking::new(256, 1024, 4096, 256).ok();
    // Too little for all of the files at once.
    let little = BuildOptions { memory: 1, ..options(2) };
    let built = [
        ("small", options(4)),
        ("large", BuildOptions { large: true, ..options(4) }),
        ("pieces", little),
        ("large pieces", BuildOptions { large: true, ..little }),
        ("chunked", BuildOptions { chunking, ..options(4) }),
        ("chunked pieces", BuildOptions { chunking, ..little }),
    ];
    let mut segments: Vec<_> =
        built.iter().map(|(name, options)| (*name, corpus.build(name, options))).collect();
    let dir = corpus.dir.path();
    let count = corpus.inputs.len();
    for (name, first, second) in [
        ("compacted", options(2), options(3)),
        ("compacted large", BuildOptions { large: true, ..options(2) }, options(3)),
        (
            "compacted chunks",
            BuildOptions { chunking, ..options(2) },
            BuildOptions { chunking, ..options(1) },
        ),
    ] {
        let part = |nth: usize, from: usize, to: usize, options| {
            build_part(dir, &format!("{name} {nth}"), &corpus.inputs[from..to], options)
        };
        let parts = [
            part(0, 0, count / 3, &first),
            part(1, count / 3, count / 3, &second),
            part(2, count / 3, count - 1, &second),
        ];
        let step = dir.join(format!("{name} step"));
        compact(&step, dir, &parts, 2).unwrap();
        let parts = [Segment::open(&step).unwrap(), part(3, count - 1, count, &first)];
        compact(&dir.join(name), dir, &parts, 2).unwrap();
        let segment = Segment::open(&dir.join(name)).unwrap();
        segment.verify().unwrap();
        segments.push((name, segment));
    }
    segments
}

#[test]
fn queries_never_lose_a_file() {
    let mut rng = Rng(0x5eed);
    let mut files = small_files(&mut rng);
    files.extend(large_files(&mut rng));
    let corpus = Corpus::new(files);
    let segments = segments(&corpus);
    assert!(segments[0].1.tile_count() > 4 && segments[2].1.tile_count() > 4);
    let mut extra = vec![0; segments.len()];
    for round in 0..200 {
        let query = some_query(&mut rng, &corpus.files, round % 4);
        let direct = corpus.direct(&query);
        let found: Vec<_> = segments.iter().map(|(_, segment)| ids(&[segment], &query)).collect();
        for (((name, _), found), extra) in segments.iter().zip(&found).zip(&mut extra) {
            let lost: Vec<_> = direct.iter().filter(|id| !found.contains(id)).collect();
            assert!(lost.is_empty(), "round {round}, {name}: {query:?} lost {lost:?}");
            *extra += found.len() - direct.len();
        }
        // Other than units, the ways to build differ in nothing one can ask for.
        for ((name, _), other) in segments.iter().zip(&found) {
            let same = match *name {
                // Their tiles are shorter where a piece ends, and tell more.
                "pieces" | "large pieces" => other.iter().all(|id| found[0].contains(id)),
                name => name.contains("chunk") || *other == found[0],
            };
            assert!(same, "round {round}, {name}: {query:?}: {other:?}, not {:?}", found[0]);
        }
    }
    // Few files are found that do not match.
    println!("{extra:?}");
    assert!(extra.iter().all(|&extra| extra < 4000), "{extra:?}");
}

/// Entries that push each other out of the table of repeats are stored again
/// and again. Once their row is sorted each is there once, and a merge must
/// still take the few that are left.
#[test]
fn a_row_of_repeats_survives_a_merge() {
    // Of so many entries, a few pairs share a slot.
    let text = Rng(13).bytes(4000);
    let files = vec![text.repeat(2100), b"other".to_vec(), text.repeat(3), text.clone()];
    let corpus = Corpus::new(files);
    for (name, large) in [("large", true), ("small", false)] {
        let options = BuildOptions { large, ..options(2) };
        let part = |part: &str, from: usize, to: usize| {
            let name = format!("{name}{part}");
            build_part(corpus.dir.path(), &name, &corpus.inputs[from..to], &options)
        };
        let parts = [part("a", 0, 2), part("b", 2, 4)];
        assert!((parts[0].entry_count() < 20_000) == large, "{}", parts[0].entry_count());
        compact(&corpus.path(name), corpus.dir.path(), &parts, 2).unwrap();
        let merged = Segment::open(&corpus.path(name)).unwrap();
        merged.verify().unwrap();
        for literal in text.windows(4).chain([&b"other"[..]]) {
            let query = lit(literal);
            assert_eq!(ids(&[&merged], &query), corpus.direct(&query), "{literal:x?}");
        }
    }
}

/// They may differ in which repeats they drop, but not in what is found.
#[test]
fn every_kernel_finds_the_same() {
    let mut rng = Rng(3);
    let mut files = small_files(&mut rng);
    files.extend(large_files(&mut rng));
    let corpus = Corpus::new(files);
    let build =
        |kernels: Kernels| corpus.build(kernels.name, &BuildOptions { kernels, ..options(1) });
    let segments: Vec<_> = Kernels::available().into_iter().map(build).collect();
    for _ in 0..2000 {
        let query = lit(&some_literal(&mut rng, &corpus.files));
        let found: Vec<_> = segments.iter().map(|segment| ids(&[segment], &query)).collect();
        assert!(found.iter().all(|other| *other == found[0]), "{query:?}: {found:?}");
    }
}

/// Rows with many entries and more than 65,536 files, as only a merge of
/// segments can have, with every coding of a list.
#[test]
fn many_files_are_the_union_of_their_parts() {
    let mut rng = Rng(9);
    // One pack of small samples: every file has the first four bytes, half
    // the second, few the third.
    let (mut pack, mut inputs, mut files) = (Vec::new(), Vec::new(), Vec::new());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pack");
    for nth in 0..23_000u64 {
        let mut data = b"EVERYWHERE".to_vec();
        if rng.below(2) == 0 {
            data.extend(b"-HALF");
        }
        if rng.below(40) == 0 {
            data.extend(b"-SOME");
        }
        data.extend(rng.text(6, b"xyz"));
        let mut encoder = zstd::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_checksum(true).unwrap();
        std::io::Write::write_all(&mut encoder, &data).unwrap();
        let frame = encoder.finish().unwrap();
        let form = Form::Pack { offset: pack.len() as u64, len: frame.len() as u64 };
        inputs.push((nth, path.clone(), form));
        pack.extend(frame);
        files.push(data);
    }
    std::fs::write(&path, pack).unwrap();
    let part = |name: &str, first: u64, large| {
        let inputs: Vec<_> =
            inputs.iter().map(|(id, path, form)| (first + id, path.clone(), *form)).collect();
        build_part(dir.path(), name, &inputs, &BuildOptions { large, ..options(4) })
    };
    let parts = [part("a", 0, true), part("b", 100_000, false), part("c", 200_000, true)];
    let merged = dir.path().join("merged");
    compact(&merged, dir.path(), &parts, 4).unwrap();
    let merged = Segment::open(&merged).unwrap();
    merged.verify().unwrap();
    assert!(merged.file_count() > 1 << 16);
    let bytes = |segment: &Segment| segment.sections()[0].len;
    // Sorted rows are shorter than their entries.
    assert!(bytes(&merged) < 3 * bytes(&parts[1]), "{} {}", bytes(&merged), bytes(&parts[1]));
    let mut literals: Vec<_> = (0..300).map(|_| some_literal(&mut rng, &files)).collect();
    literals.extend([b"EVER".to_vec(), b"HALF".to_vec(), b"-SOM".to_vec(), b"HAL".to_vec()]);
    for literal in literals {
        let query = lit(&literal);
        let found = ids(&[&merged], &query);
        assert_eq!(found, ids(&parts.iter().collect::<Vec<_>>(), &query), "{literal:x?}");
        let direct = files.iter().filter(|data| contains(data, &literal)).count();
        assert!(found.len() >= 3 * direct, "{literal:x?}");
        if literal.len() <= 4 {
            assert_eq!(found.len(), 3 * direct, "{literal:x?}");
        }
    }
    let all: Vec<_> = ids(&[&merged], &Query::All);
    assert_eq!(all.len(), 3 * files.len());
    // Each file has its own size, wherever it is.
    for file in 0..merged.file_count() {
        let file = merged.file(file).unwrap();
        assert_eq!(file.size, files[file.catalog_id as usize % 100_000].len() as u64);
    }
}
