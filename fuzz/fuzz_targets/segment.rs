//! Changes a segment here and there and reads everything it can of it.
//!
//! A damaged segment must come out as an error, never a panic, a hang or
//! a read outside the map. The harness makes the checksums right again so that
//! damage gets past them and into the decoders.
#![no_main]

#[path = "../../crates/ursadb-core/tests/common/mod.rs"]
mod common;

use common::{lit, reseal, small_files, Corpus, Rng};
use libfuzzer_sys::fuzz_target;
use std::io::Write;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use ursadb_core::{select, BuildOptions, Chunking, Query, Segment};

/// A plain segment and a chunked one.
static GOOD: OnceLock<[Vec<u8>; 2]> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let good = GOOD.get_or_init(|| {
        let corpus = Corpus::new(small_files(&mut Rng(1)));
        [None, Some(Chunking::new(15, 32, 96, 16).unwrap())].map(|chunking| {
            let name = if chunking.is_some() { "chunked" } else { "plain" };
            corpus.build(name, &BuildOptions { chunking, ..Default::default() });
            std::fs::read(corpus.path(name)).unwrap()
        })
    });
    let Some((which, edits)) = data.split_first() else {
        return;
    };
    let mut bytes = good[*which as usize % 2].clone();
    // Each edit is a place, the header twice as likely as the rest, and four bytes.
    for edit in edits.chunks_exact(8) {
        let place = u32::from_le_bytes(edit[..4].try_into().unwrap()) as usize;
        let end = if place % 2 == 0 { 400 } else { bytes.len() };
        let at = 12 + place / 2 % (end - 16);
        bytes[at..at + 4].copy_from_slice(&edit[4..]);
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
    for query in [Query::All, lit(b"abc"), lit(b"some wide text"), lit(b"w\0i\0d\0e\0 \0")] {
        let _ = select(&[&segment], &query, deadline);
    }
});
