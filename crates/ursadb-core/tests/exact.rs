//! What segments answer, against direct search in the files.

mod common;

use common::*;
use std::collections::{BTreeMap, BTreeSet};
use ursadb_core::{compact, BuildOptions, Chunking, Form, Kernels, Query, Segment};

fn options(workers: usize) -> BuildOptions {
    BuildOptions { workers, ..Default::default() }
}

/// Every three and four bytes of plain files are listed with the files that
/// have them and no other, and so are values that no file has.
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
    assert!(values.len() > 50_000);
    for (value, files) in values {
        let mut found = ids(&[segment], &lit(&value));
        // Where all high bits are set, wide text is stored as well.
        if value.iter().all(|&byte| byte >= 0x80) {
            found.retain(|id| files.contains(id));
        }
        assert!(found.iter().eq(&files), "{value:x?}: {found:?}, not {files:?}");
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
    assert!(segments[0].1.tile_count() > 5 && segments[2].1.tile_count() > 5);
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
    assert!(extra.iter().all(|&extra| extra < 1500), "{extra:?}");
}

/// Words that push each other out of the table of repeats are stored again
/// and again. Once their row is sorted by suffix each is there once, and a
/// merge must still take the few that are left.
#[test]
fn a_row_of_repeats_survives_a_merge() {
    // The values of places 1 and 2, which share a slot.
    let one = 0x9e37_79b9u32;
    let one = (0..5).fold(1u32, |x, _| x.wrapping_mul(2u32.wrapping_sub(x.wrapping_mul(one))));
    let pair = [one.to_le_bytes(), one.wrapping_mul(2).to_le_bytes()].concat();
    let mut files = vec![pair.repeat(300_000), b"other".to_vec(), pair.repeat(3), pair.clone()];
    files.push(pair[..3].to_vec());
    let corpus = Corpus::new(files);
    for (name, large) in [("large", true), ("small", false)] {
        let options = BuildOptions { large, ..options(2) };
        let part = |part: &str, from: usize, to: usize| {
            build_part(
                corpus.dir.path(),
                &format!("{name}{part}"),
                &corpus.inputs[from..to],
                &options,
            )
        };
        let parts = [part("a", 0, 2), part("b", 2, 5)];
        assert!((parts[0].entry_count() < 3000) == large, "{}", parts[0].entry_count());
        compact(&corpus.path(name), corpus.dir.path(), &parts, 2).unwrap();
        let merged = Segment::open(&corpus.path(name)).unwrap();
        merged.verify().unwrap();
        for literal in [&pair[..4], &pair[4..], &pair[..3], &pair[..], b"other"] {
            assert_eq!(
                ids(&[&merged], &lit(literal)),
                corpus.direct(&lit(literal)),
                "{literal:x?}"
            );
        }
    }
}

#[test]
fn every_kernel_writes_the_same_segment() {
    let mut rng = Rng(3);
    let mut files = small_files(&mut rng);
    files.extend(large_files(&mut rng));
    let corpus = Corpus::new(files);
    let mut first: Option<Vec<u8>> = None;
    for kernels in Kernels::available() {
        let name = kernels.name;
        corpus.build(name, &BuildOptions { kernels, ..options(1) });
        let bytes = std::fs::read(corpus.path(name)).unwrap();
        assert!(*first.get_or_insert_with(|| bytes.clone()) == bytes, "{name}");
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
    // Gaps and bitmaps make long rows shorter than their entries.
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
    let file = merged.file(50_000).unwrap();
    assert_eq!((file.catalog_id, file.size), (204_000, files[4000].len() as u64));
}
