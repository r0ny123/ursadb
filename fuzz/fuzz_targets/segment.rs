//! Changes a segment here and there and reads everything it can of it.
//!
//! A damaged segment must come out as an error, never a panic, a hang or
//! a read outside the map. The harness makes the checksums right again so that
//! damage gets past them and into the decoders.
#![no_main]

#[path = "../../crates/ursadb-core/tests/common/mod.rs"]
mod common;

use common::{files_of_long_rows, lit, reseal, section, small_files, Corpus, Rng};
use libfuzzer_sys::fuzz_target;
use std::io::Write;
use std::sync::LazyLock;
use std::time::{Duration, Instant};
use ursadb_core::{compact, select, BuildOptions, Chunking, Query, Section, Segment};

/// A plain segment, a chunked one, and one with sorted rows.
static GOOD: LazyLock<[Vec<u8>; 3]> = LazyLock::new(|| {
    let (small, long) = (small_files(&mut Rng(1)), files_of_long_rows(&mut Rng(1)));
    let options = BuildOptions { workers: 1, ..Default::default() };
    let chunking = Chunking::new(15, 32, 96, 16).ok();
    [
        (small.clone(), options),
        (small, BuildOptions { chunking, ..options }),
        (long, BuildOptions { large: true, ..options }),
    ]
    .map(|(files, options)| {
        let corpus = Corpus::new(files);
        corpus.build("segment", &options);
        std::fs::read(corpus.path("segment")).unwrap()
    })
});

// Building them takes about as long as an input may.
fuzz_target!(init: LazyLock::force(&GOOD), |data: &[u8]| {
    let Some((which, edits)) = data.split_first() else {
        return;
    };
    let which = *which as usize % 3;
    let mut bytes = GOOD[which].clone();
    let rows_end = section(&bytes, Section::Directory).start;
    // Each edit is a place, in the header, the rows or anywhere, and four bytes.
    for edit in edits.chunks_exact(8) {
        let place = u32::from_le_bytes(edit[..4].try_into().unwrap()) as usize;
        let end = [400, rows_end, bytes.len()][place % 3];
        let at = 12 + place / 3 % (end - 16);
        bytes[at..at + 4].copy_from_slice(&edit[4..]);
    }
    if which == 2 {
        // To go through all rows there can be takes seconds. This ends that
        // behind the sorted ones, whose numbers are low.
        let group = rows_end + 76 * 64 * 64;
        bytes[group..group + 76].fill(0x7f);
    }
    reseal(&mut bytes);
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(&bytes).unwrap();
    let Ok(segment) = Segment::open(file.path()) else {
        return;
    };
    let _ = segment.verify();
    for id in 0..segment.file_count().min(64) {
        let _ = segment.file(id);
    }
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    let literals = [&b"abc"[..], b"some wide text", b"w\0i\0d\0e\0 \0", b"jjr", b"ZF\x01y"];
    for query in literals.map(lit).into_iter().chain([Query::All]) {
        let _ = select(&[&segment], &query, deadline);
    }
    let dir = tempfile::tempdir().unwrap();
    let _ = compact(&dir.path().join("merged"), dir.path(), &[segment], 1);
});
