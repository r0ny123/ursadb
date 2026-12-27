//! Parses arbitrary text as a query and runs it on a small segment.
//!
//! The query comes from mquery's translator, so a malformed or hostile one
//! must be refused with an error, never a panic or a stack overflow.
#![no_main]

#[path = "../../crates/ursadb-core/tests/common/mod.rs"]
mod common;

use common::{small_files, Corpus, Rng};
use libfuzzer_sys::fuzz_target;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use ursadb_core::{select, BuildOptions, Query, Segment};

static SEGMENT: OnceLock<Segment> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(query) = Query::from_json(text) else {
        return;
    };
    let segment = SEGMENT.get_or_init(|| {
        let corpus = Corpus::new(small_files(&mut Rng(1)));
        corpus.build("segment", &BuildOptions::default())
    });
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    let _ = select(&[segment], &query, deadline);
});
