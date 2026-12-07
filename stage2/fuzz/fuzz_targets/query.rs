//! Parses arbitrary text as a query and runs it on the golden segment.
//!
//! The query comes from mquery's translator, so a malformed or hostile one
//! must be refused with an error, never a panic or a stack overflow.
#![no_main]

use libfuzzer_sys::fuzz_target;
use s2core::{select, Query, Segment};
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

static GOLDEN: OnceLock<Segment> = OnceLock::new();

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(query) = Query::from_json(text) else {
        return;
    };
    let segment = GOLDEN.get_or_init(|| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../s2core/tests/fixtures/v1.s2seg");
        Segment::open(&path).unwrap()
    });
    let deadline = Some(Instant::now() + Duration::from_secs(1));
    let _ = select(&[segment], &query, deadline);
});
