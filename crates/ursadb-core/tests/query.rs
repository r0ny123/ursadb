//! The query language, and how results of several segments come together.

mod common;

use common::*;
use serde_json::Value;
use std::path::Path;
use std::time::{Duration, Instant};
use ursadb_core::{select, select_count, BuildOptions, Error, Query, Segment};

/// Expected candidates come from mquery's exact per-file model
/// (tools/coverage/model.py) run on the same files and IR.
#[test]
fn golden_translator_ir_matches_exact_model() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let hex = |s: &str| -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    };
    let files = golden["files"].as_array().unwrap().iter();
    let files = files.map(|file| hex(file.as_str().unwrap())).collect();
    let corpus = Corpus::new(files);
    let segment = corpus.build("segment", &BuildOptions::default());
    for case in golden["cases"].as_array().unwrap() {
        let query = Query::from_value(&case["ir"]).unwrap();
        let expected: Vec<u64> =
            case["ids"].as_array().unwrap().iter().map(|id| 100 + id.as_u64().unwrap()).collect();
        assert_eq!(ids(&[&segment], &query), expected, "{}", case["ir"]);
    }
}

#[test]
fn unknown_or_malformed_ir_is_refused() {
    for json in [
        r#"{"lit":"61626364","nocase":true}"#,
        r#"{"op":"literal","bytes":"61626364"}"#,
        r#"{"lit":"616"}"#,
        r#"{"lit":"zz"}"#,
        r#"{"lit":"+f"}"#,
        r#"{"lit":97}"#,
        r#"{"and":[]}"#,
        r#"{"or":{}}"#,
        r#"{"min":0,"of":["all"]}"#,
        r#"{"min":2,"of":["all"]}"#,
        r#"{"min":1}"#,
        r#"{"min":1,"of":["all"],"x":1}"#,
        r#"{"filesize_lt":-1}"#,
        r#"{"filesize_le":1.5}"#,
        r#"{"size":[[5,4]]}"#,
        r#"{"size":[[1]]}"#,
        r#"{"filesize_gt":1}"#,
        r#""any""#,
        r#"{"and":[{"lit":"61626364"},{"xor":1}]}"#,
        "{}",
        "[]",
        "null",
    ] {
        assert!(matches!(Query::from_json(json), Err(Error::Query(_))), "{json}");
    }
}

#[test]
fn segments_are_searched_together_until_the_deadline() {
    let mut rng = Rng(31);
    let corpus = Corpus::new((0..60).map(|len| rng.text(60 + 3 * len, b"abcdefg")).collect());
    // The same catalog ids again in later segments.
    let parts: Vec<Segment> = [0..20, 20..40, 10..30, 40..60, 0..1]
        .into_iter()
        .enumerate()
        .map(|(nth, range)| {
            let options = BuildOptions::default();
            build_part(corpus.dir.path(), &nth.to_string(), &corpus.inputs[range], &options)
        })
        .collect();
    let all: Vec<_> = parts.iter().collect();
    let apart = [&parts[0], &parts[1], &parts[3]];
    let far = Some(Instant::now() + Duration::from_secs(3600));
    for json in [
        r#""all""#,
        r#"{"lit":"61626364"}"#,
        r#"{"and":[{"lit":"616263"},{"lit":"676665"}]}"#,
        r#"{"or":[{"lit":"67676767"},{"size":[[100,150]]}]}"#,
        r#"{"min":2,"of":[{"lit":"616161"},{"lit":"626262"},{"lit":"636363"}]}"#,
        r#"{"lit":"7a7a7a7a"}"#,
    ] {
        let query = Query::from_json(json).unwrap();
        let found = select(&all, &query, far).unwrap();
        assert!(found.complete && found.ids == corpus.direct(&query), "{json}");
        let count = found.ids.len() as u64;
        assert_eq!(select_count(&apart, &query, far).unwrap(), (count, true), "{json}");
        let late = Some(Instant::now());
        assert!(!select(&all, &query, late).unwrap().complete, "{json}");
        assert_eq!(select_count(&all, &query, late).unwrap(), (0, false), "{json}");
    }
    assert_eq!(select(&[], &Query::All, None).unwrap().ids, [0; 0]);
}
