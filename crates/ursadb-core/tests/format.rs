//! The bytes of a segment: what they are, and what happens when they change.

mod common;

use common::*;
use sha2::{Digest, Sha256};
use std::path::Path;
use ursadb_core::{
    compact, select, BuildOptions, Chunking, Error, Kernels, Query, Section, Segment, CAP_UNITS,
};

/// Files of all sorts, one of them packed, and queries that read some of everything.
fn corpus() -> (Corpus, Vec<Query>) {
    let mut rng = Rng(11);
    let mut files = small_files(&mut rng);
    files.truncate(40);
    let packed = rng.bytes((1 << 20) + 5000);
    let mut queries = vec![Query::All, Query::Size(vec![(3, 100)])];
    queries.extend([&packed[..40], &packed[1 << 20..][..3], b"jjr", b"ZF\x01y"].map(lit));
    queries.extend((0..60).map(|_| lit(&some_literal(&mut rng, &files))));
    files.push(packed);
    files.extend(files_of_long_rows(&mut rng));
    (Corpus::new(files), queries)
}

fn ways() -> [(&'static str, BuildOptions); 3] {
    let options = BuildOptions { workers: 2, ..Default::default() };
    let chunking = Chunking::new(256, 1024, 4096, 256).ok();
    [
        ("small", options),
        ("large", BuildOptions { large: true, ..options }),
        ("chunked", BuildOptions { chunking, ..options }),
    ]
}

/// Opens these bytes as a segment.
fn open(dir: &Path, bytes: &[u8]) -> Result<Segment, Error> {
    let path = dir.join("changed");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, bytes).unwrap();
    Segment::open(&path)
}

/// Checks that nobody is told anything wrong by this damaged segment.
fn check_damaged(dir: &Path, bytes: &[u8], queries: &[Query], right: &[Vec<u64>], what: &str) {
    let Ok(segment) = open(dir, bytes) else {
        return;
    };
    assert!(segment.verify_checksums().is_err(), "{what}");
    for (query, right) in queries.iter().zip(right) {
        // Opened anew: pages that were fine are not checked again.
        if let Ok(found) = select(&[&segment], query, None) {
            assert_eq!(found.ids, *right, "{what}: {query:?}");
        }
    }
    let result = dir.join("merged");
    assert!(compact(&result, dir, &[segment], 2).is_err() && !result.exists(), "{what}");
}

#[test]
fn damage_is_an_error_and_never_another_answer() {
    let (corpus, queries) = corpus();
    let dir = corpus.dir.path();
    let mut rng = Rng(5);
    for (name, options) in ways() {
        let segment = corpus.build(name, &options);
        let right: Vec<_> = queries.iter().map(|query| ids(&[&segment], query)).collect();
        let good = std::fs::read(corpus.path(name)).unwrap();
        // A bit in each section, in each of the pages that matter most, and anywhere.
        let sections = segment.sections().iter().filter(|section| section.len > 0);
        let mut places: Vec<_> = sections
            .map(|section| section.offset as usize + rng.below(section.len as usize))
            .collect();
        places.extend([0, 9, 13, 17, 40, 60, 500, 4000]);
        places.extend((0..20).map(|_| rng.below(good.len())));
        for at in places {
            let mut bytes = good.clone();
            bytes[at] ^= 1 << rng.below(8);
            check_damaged(dir, &bytes, &queries, &right, &format!("{name}, byte {at}"));
        }
        for len in [0, 7, 9, 100, 4096, good.len() / 2, good.len() - 4096, good.len() - 1] {
            assert!(open(dir, &good[..len]).is_err(), "{name} cut to {len}");
        }
        assert!(open(dir, &[&good[..], b"x"].concat()).is_err());
        // Pages in each other's place.
        for _ in 0..8 {
            let pages = (good.len() / 4096) - 1;
            let (a, b) = (4096 * rng.below(pages), 4096 * rng.below(pages));
            let mut bytes = good.clone();
            bytes.copy_within(a..a + 4096, b);
            bytes[a..a + 4096].copy_from_slice(&good[b..b + 4096]);
            if bytes != good {
                check_damaged(dir, &bytes, &queries, &right, &format!("{name}, pages {a} {b}"));
            }
        }
    }
}

/// Bytes that no builder wrote, but with the right checksums, are
/// refused or read as something else. They never make a reader panic.
#[test]
fn made_up_segments_do_no_harm() {
    let (corpus, queries) = corpus();
    let mut rng = Rng(6);
    for (name, options) in ways() {
        let segment = corpus.build(name, &options);
        let good = std::fs::read(corpus.path(name)).unwrap();
        let mut resealed = good.clone();
        reseal(&mut resealed);
        assert!(resealed == good, "the test seals as the builder does");
        let sections = &segment.sections()[..Section::PageSums as usize];
        let sections = sections.iter().map(|at| at.offset as usize..(at.offset + at.len) as usize);
        let sections: Vec<_> = sections.filter(|section| !section.is_empty()).collect();
        // The groups of the directory that have long rows.
        let is_long = |at: &usize| good[at + 12..at + 76].iter().any(|&size| size > 127);
        let groups = section(&good, Section::Directory).step_by(76).filter(is_long);
        let groups: Vec<_> = groups.map(|at| at..at + 76).collect();
        let other = BuildOptions { large: false, ..options };
        build_part(corpus.dir.path(), "other", &corpus.inputs[50..90], &other);
        for round in 0..30 {
            let mut bytes = good.clone();
            for _ in 0..1 + rng.below(4) {
                let places = [&sections, &groups, &groups][rng.below(3)];
                let place = &places[rng.below(places.len())];
                let byte = &mut bytes[place.start + rng.below(place.len())];
                *byte = [0, 0xff, 0x7f, *byte ^ 1, *byte ^ 0x80, rng.next() as u8][rng.below(6)];
            }
            // The header's fields: counts, sections and constants.
            if round % 3 == 0 {
                bytes[12 + rng.below(380)] ^= 1 << rng.below(8);
            }
            reseal(&mut bytes);
            let Ok(segment) = open(corpus.dir.path(), &bytes) else {
                continue;
            };
            let _ = segment.verify();
            for query in queries.iter().take(12) {
                let _ = select(&[&segment], query, None);
            }
            let merged = corpus.path("merged");
            let other = Segment::open(&corpus.path("other")).unwrap();
            let result = compact(&merged, corpus.dir.path(), &[segment, other], 1);
            assert!(!matches!(result, Err(Error::Io(_))), "{result:?}");
            let _ = std::fs::remove_file(merged);
        }
        std::fs::remove_file(corpus.path("other")).unwrap();
    }
}

/// No builder writes tiles in a chunked segment, and a query on units could
/// not use them.
#[test]
fn a_chunked_segment_has_no_tiles() {
    let corpus = Corpus::new(vec![Rng(7).bytes(5 << 20)]);
    corpus.build("segment", &BuildOptions::default());
    let mut bytes = std::fs::read(corpus.path("segment")).unwrap();
    // It gets a units section, of what were sizes, and says so.
    let size = 32 + 24 * Section::Sizes as usize;
    bytes.copy_within(size + 8..size + 24, 32 + 24 * Section::Units as usize + 8);
    bytes[12] |= CAP_UNITS as u8;
    reseal(&mut bytes);
    let error = open(corpus.dir.path(), &bytes).err().unwrap().to_string();
    assert!(error.contains("section lengths"), "{error}");
}

#[test]
fn other_versions_are_refused() {
    let corpus = Corpus::new(vec![b"abcdef".to_vec()]);
    corpus.build("segment", &BuildOptions::default());
    let mut bytes = std::fs::read(corpus.path("segment")).unwrap();
    bytes[8] = 1;
    let result = open(corpus.dir.path(), &bytes);
    assert!(matches!(result, Err(Error::UnsupportedVersion(1))));
    bytes[0] = b'X';
    assert!(matches!(open(corpus.dir.path(), &bytes), Err(Error::BadMagic)));
}

/// The format does not change by accident. The header is left out: it has
/// the inputs' paths and times in it. Short rows keep repeats, so the bytes
/// also change with which of them the plain kernel drops.
#[test]
fn the_same_files_make_the_same_bytes() {
    let mut rng = Rng(42);
    let mut files = small_files(&mut rng);
    files.push(rng.bytes(3 << 19));
    let corpus = Corpus::new(files);
    let kernels = *Kernels::available().last().unwrap();
    let options = BuildOptions { workers: 1, kernels, ..Default::default() };
    let chunking = Some(Chunking::default());
    let mut all = Sha256::new();
    for (name, options) in [("whole", options), ("chunked", BuildOptions { chunking, ..options })] {
        corpus.build(name, &options);
        all.update(&std::fs::read(corpus.path(name)).unwrap()[4096..]);
    }
    let digest: String = all.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        digest, "1f8ee9b45bc6b7544a9eba06080f5267883b1801313881c208ed91bdc89653b4",
        "a change of the format needs a new version"
    );
}

#[test]
fn a_fast_copy_serves_everything_but_rows_and_tiles() {
    let (corpus, queries) = corpus();
    let dir = corpus.dir.path();
    for (name, options) in ways() {
        let segment = corpus.build(name, &options);
        let right: Vec<_> = queries.iter().map(|query| ids(&[&segment], query)).collect();
        let fast = corpus.path(&format!("{name} fast"));
        std::fs::create_dir(&fast).unwrap();
        let copy = Segment::write_fast_copy(&corpus.path(name), &fast).unwrap();
        assert_eq!(copy, fast.join(format!("{name}.fast")));
        // Tables that only the copy has intact show that they are read there.
        let whole = std::fs::read(corpus.path(name)).unwrap();
        let mut bytes = whole.clone();
        let tables =
            section(&bytes, Section::Directory).start..section(&bytes, Section::SumSums).start;
        bytes[tables].fill(0xee);
        std::fs::remove_file(corpus.path(name)).unwrap();
        std::fs::write(corpus.path(name), &bytes).unwrap();
        let segment = Segment::open_with_fast_copy(&corpus.path(name), &fast).unwrap();
        assert!(segment.has_fast_copy());
        // But a good copy does not hide that the segment is damaged.
        assert!(segment.verify_checksums().is_err());
        for (query, right) in queries.iter().zip(&right) {
            assert_eq!(ids(&[&segment], query), *right);
        }
        std::fs::remove_file(corpus.path(name)).unwrap();
        std::fs::write(corpus.path(name), &whole).unwrap();
        Segment::open_with_fast_copy(&corpus.path(name), &fast).unwrap().verify().unwrap();
        // A damaged copy gives no other answers than a damaged segment, and
        // that of another segment is not used.
        let good = std::fs::read(&copy).unwrap();
        for at in [100, good.len() - 1] {
            let mut bytes = good.clone();
            bytes[at] ^= 1;
            std::fs::write(&copy, bytes).unwrap();
            let segment = Segment::open_with_fast_copy(&corpus.path(name), &fast).unwrap();
            assert!(!segment.has_fast_copy());
        }
        let mut bytes = good;
        bytes[5000] ^= 1;
        std::fs::write(&copy, bytes).unwrap();
        let segment = Segment::open_with_fast_copy(&corpus.path(name), &fast).unwrap();
        assert!(segment.verify_checksums().is_err());
    }
    assert!(!Segment::open_with_fast_copy(&corpus.path("small"), dir).unwrap().has_fast_copy());
}

#[test]
fn a_query_says_how_many_bytes_it_read() {
    let corpus = Corpus::new(small_files(&mut Rng(8)));
    let segment = corpus.build("segment", &BuildOptions::default());
    let touched =
        |segments: &[&Segment], query: &Query| select(segments, query, None).unwrap().bytes_touched;
    // The catalog ids, less than a page of them, and nothing else.
    assert!(touched(&[&segment], &Query::All) <= 2 * 4096);
    let hit = touched(&[&segment], &lit(b"abca"));
    assert!((3 * 4096..=8 * 4096).contains(&hit), "{hit}");
    let miss = touched(&[&segment], &lit(b"\x03\x05\x07\x09"));
    assert!(miss > 0 && miss < hit, "{miss}");
    // Each segment counts for itself.
    let other = corpus.build("other", &BuildOptions { large: true, ..Default::default() });
    let both = touched(&[&segment, &other], &lit(b"abca"));
    assert_eq!(both, hit + touched(&[&other], &lit(b"abca")));
}
