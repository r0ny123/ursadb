//! Chunked segments: what queries find in them.
//!
//! The one rule: a file that holds what a query asks for is always among
//! the candidates. Inside a `near`, files may only be left out that do not
//! hold the bytes close enough together.

mod common;

use common::{ids as select_ids, wide, Corpus, Rng};
use ursadb_core::{BuildOptions, Chunking, Error, Form, Query, Segment};

/// Cuts every 1024 bytes, whatever the content, so a test knows where.
fn fixed() -> Chunking {
    Chunking::new(1024, 1024, 1024, 256).unwrap()
}

/// Builds `files` (catalog ids from 100) as a chunked segment.
fn chunked(files: &[Vec<u8>], chunking: Chunking) -> (Corpus, Segment) {
    let corpus = Corpus::new(files.to_vec());
    let chunking = Some(chunking);
    let segment = corpus.build("segment", &BuildOptions { chunking, ..Default::default() });
    (corpus, segment)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lit(bytes: &[u8]) -> String {
    format!(r#"{{"lit":"{}"}}"#, hex(bytes))
}

fn near(node: &str, span: usize) -> String {
    format!(r#"{{"near":{node},"span":{span}}}"#)
}

/// Counts files from 1.
fn ids(segment: &Segment, ir: &str) -> Vec<u64> {
    let found = select_ids(&[segment], &Query::from_json(ir).unwrap());
    found.iter().map(|id| id - 99).collect()
}

/// `ABCD`, filler, `WXYZ`: `len` bytes in all.
fn pattern(len: usize) -> Vec<u8> {
    [b"ABCD".as_slice(), &vec![b'Q'; len - 8], b"WXYZ"].concat()
}

/// A file of `x` with `pattern` at `at`.
fn planted(len: usize, pattern: &[u8], at: usize) -> Vec<u8> {
    let mut file = vec![b'x'; len];
    file[at..at + pattern.len()].copy_from_slice(pattern);
    file
}

#[test]
fn a_window_across_a_cut_is_found_in_the_seam() {
    let pattern = pattern(256);
    // Every gram of the pattern, but its two ends five chunks apart.
    let decoy = [b"ABCDQQQQ".as_slice(), &[b'x'; 5000], b"QQQQWXYZ"].concat();
    let files = [
        planted(3000, &pattern, 1024 - 255), // all but the last byte before the cut
        planted(3000, &pattern, 1024 - 1),   // all but the first byte after it
        planted(3000, &pattern, 1100),       // inside one chunk
        decoy,
    ];
    let (_corpus, segment) = chunked(&files, fixed());
    let query = near(&lit(&pattern), 256);
    assert_eq!(ids(&segment, &query), [1, 2, 3]);
    let ends = format!(r#"{{"and":[{},{}]}}"#, lit(b"ABCDQQQQ"), lit(b"QQQQWXYZ"));
    assert_eq!(ids(&segment, &near(&ends, 256)), [1, 2, 3]);
    // A literal of its own is no further apart than it is long.
    assert_eq!(ids(&segment, &lit(&pattern)), [1, 2, 3]);
    assert_eq!(ids(&segment, &ends), [1, 2, 3, 4]);
}

#[test]
fn a_span_longer_than_the_window_is_not_looked_for_in_units() {
    let pattern = pattern(257);
    // Split 256 + 1 and 1 + 256: no chunk and no seam holds both ends.
    let files = [planted(3000, &pattern, 1024 - 256), planted(3000, &pattern, 1024 - 1)];
    let (_corpus, segment) = chunked(&files, fixed());
    let ends = format!(r#"{{"and":[{},{}]}}"#, lit(b"ABCD"), lit(b"WXYZ"));
    assert_eq!(ids(&segment, &lit(&pattern)), [1, 2]);
    assert_eq!(ids(&segment, &near(&lit(&pattern), 257)), [1, 2]);
    assert_eq!(ids(&segment, &near(&ends, 257)), [1, 2]);
    // A literal longer than the span it is given is taken at its length.
    assert_eq!(ids(&segment, &near(&lit(&pattern), 256)), [1, 2]);
    // What the rule is for: asked for within the window, the ends are in no
    // unit together, and both files would be lost.
    assert_eq!(ids(&segment, &near(&ends, 256)), [0u64; 0]);
    // One byte shorter and the seam holds it at either split.
    let pattern = self::pattern(256);
    let shorter = [planted(3000, &pattern, 1024 - 255), planted(3000, &pattern, 1023)];
    let (_corpus, segment) = chunked(&shorter, fixed());
    assert_eq!(ids(&segment, &near(&ends, 256)), [1, 2]);
}

#[test]
fn a_shared_chunk_or_seam_counts_for_every_file_it_is_in() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (a, b, c) = (rng.text(1024, b"ab"), rng.text(1024, b"cd"), rng.text(1024, b"ef"));
    let across = [&a[1000..], &b[..40]].concat();
    let files = [[a.clone(), b.clone()].concat(), [a, b.clone(), c].concat(), b];
    let (_corpus, segment) = chunked(&files, fixed());
    // a, b and their seam; then c and its seam with b. The third file adds nothing.
    let units = segment.units().unwrap();
    assert_eq!((units.count, units.input_bytes, units.unique_bytes), (5, 6144, 3072));
    assert_eq!(ids(&segment, &near(&lit(&across), 64)), [1, 2]);
    assert_eq!(ids(&segment, &near(&lit(&across[24..]), 40)), [1, 2, 3]);
}

#[test]
fn files_too_short_for_a_gram_stay_candidates() {
    let files = [Vec::new(), b"OK".to_vec(), b"WXYZ".to_vec(), b"ABCDxWXYZ".to_vec()];
    let (_corpus, segment) = chunked(&files, Chunking::default());
    assert_eq!(segment.units().unwrap().count, 3);
    assert_eq!(ids(&segment, r#""all""#), [1, 2, 3, 4]);
    assert_eq!(ids(&segment, r#"{"size":[[0,0]]}"#), [1]);
    // A string too short to index may be in any file, inside `near` too.
    assert_eq!(ids(&segment, &lit(b"OK")), [1, 2, 3, 4]);
    assert_eq!(ids(&segment, &near(&lit(b"OK"), 2)), [1, 2, 3, 4]);
    let wxyz = near(&lit(b"WXYZ"), 4);
    assert_eq!(ids(&segment, &wxyz), [3, 4]);
    assert_eq!(ids(&segment, &format!(r#"{{"or":[{{"size":[[1,2]]}},{wxyz}]}}"#)), [2, 3, 4]);
    let one_of = format!(r#"{{"min":1,"of":[{wxyz},{}]}}"#, lit(b"OK"));
    assert_eq!(ids(&segment, &one_of), [1, 2, 3, 4]);
    let two_of = format!(r#"{{"min":2,"of":[{wxyz},{},{}]}}"#, lit(b"OK"), near(&lit(b"ABCD"), 4));
    assert_eq!(ids(&segment, &two_of), [3, 4]);
}

#[test]
fn nodes_outside_near_are_combined_per_file() {
    let apart = [b"ABCD".as_slice(), &[b'x'; 40_000], b"WXYZ"].concat();
    let files = [apart, planted(3000, b"ABCD", 7), planted(3000, b"WXYZ", 2990)];
    let (_corpus, segment) = chunked(&files, Chunking::default());
    let (a, b) = (near(&lit(b"ABCD"), 4), near(&lit(b"WXYZ"), 4));
    assert_eq!(ids(&segment, &format!(r#"{{"min":2,"of":[{a},{b}]}}"#)), [1]);
    assert_eq!(ids(&segment, &format!(r#"{{"and":[{a},{b}]}}"#)), [1]);
    assert_eq!(ids(&segment, &format!(r#"{{"or":[{a},{b}]}}"#)), [1, 2, 3]);
    assert_eq!(ids(&segment, &format!(r#"{{"and":[{a},{{"filesize_lt":4000}}]}}"#)), [2]);
    // Alternatives stay alternatives inside one `near`.
    let either = format!(r#"{{"or":[{},{}]}}"#, lit(b"xABCDx"), lit(b"xWXYZ"));
    assert_eq!(ids(&segment, &near(&either, 6)), [1, 2, 3]);
}

#[test]
fn near_takes_only_literals_and_or() {
    for inner in [r#""all""#, r#"{"size":[[0,1]]}"#, r#"{"min":1,"of":[{"lit":"41424344"}]}"#] {
        for node in [inner.to_string(), format!(r#"{{"and":[{inner}]}}"#)] {
            assert!(matches!(Query::from_json(&near(&node, 8)), Err(Error::Query(_))), "{node}");
        }
    }
    let nested = near(&near(&lit(b"ABCD"), 4), 8);
    assert!(Query::from_json(&nested).is_err());
    for bad in [r#"{"near":{"lit":"41"}}"#, r#"{"near":{"lit":"41"},"span":-1}"#] {
        assert!(Query::from_json(bad).is_err(), "{bad}");
    }
    assert!(Query::from_json(&near(&lit(b"ABCD"), 4)).is_ok());
}

/// JSON cannot ask for it, but callers of the library can.
#[test]
fn near_around_a_file_size_is_as_wide_as_the_node() {
    // Without the empty file, the first unit would have the number of its file.
    let files = [Vec::new(), planted(3000, b"ABCD", 7)];
    let (_corpus, segment) = chunked(&files, Chunking::default());
    let sizes = Query::Size(vec![(3000, 3000)]);
    let node = Query::And(vec![Query::Lit(b"ABCD".to_vec()), sizes]);
    assert_eq!(select_ids(&[&segment], &Query::Near(Box::new(node), 8)), [101]);
}

/// Every range of units takes a page of each partition, and a block of a
/// file cut this short has many ranges.
#[test]
fn a_block_of_many_units_fits_in_memory() {
    let corpus = Corpus::new(vec![Rng(5).bytes(2 << 20)]);
    let chunking = Chunking::new(128, 128, 128, 8).ok();
    let options = BuildOptions { workers: 1, memory: 1, chunking, ..Default::default() };
    let segment = corpus.build("segment", &options);
    assert_eq!(segment.units().unwrap().input_bytes, 2 << 20);
}

/// Strings from the files, asked for within spans, alone and in pairs.
#[test]
fn near_loses_no_file_and_adds_none() {
    let mut rng = Rng(0x517c_c1b7_2722_0a95);
    let words: [Vec<u8>; 8] =
        [b"alpha", &b"beta"[..], b"gamma", b"\0\0\0\0", b"xyz", b"q", b"\xff\xfe", b"w"]
            .map(|word| if word == b"w" { wide(b"wide") } else { word.to_vec() });
    let text = |rng: &mut Rng, count: usize| -> Vec<u8> {
        (0..count).flat_map(|_| words[rng.below(8)].clone()).collect()
    };
    let shared = text(&mut rng, 300);
    let mut files = vec![Vec::new(), b"q".to_vec(), shared.clone()];
    for nth in 0..24 {
        let mut file = text(&mut rng, 20 + 40 * (nth % 5));
        if nth % 3 == 0 {
            file.extend(&shared[..600 + 10 * nth]);
            file.extend(text(&mut rng, 30));
        }
        files.push(file);
    }
    // Short chunks, so that most strings cross cuts somewhere.
    let (corpus, segment) = chunked(&files, Chunking::new(15, 32, 96, 16).unwrap());
    let whole = corpus.build("whole", &BuildOptions::default());
    assert!(segment.units().unwrap().count > 400);
    let token = |rng: &mut Rng| {
        let file = &files[3 + rng.below(files.len() - 3)];
        let len = 1 + rng.below(16);
        let at = rng.below(file.len() - len);
        file[at..at + len].to_vec()
    };
    for round in 0..600 {
        let tokens: Vec<_> = (0..2 + round % 3).map(|_| token(&mut rng)).collect();
        let op = ["and", "or"][rng.below(2)];
        let node = tokens.iter().map(|token| lit(token)).collect::<Vec<_>>().join(",");
        let node = format!(r#"{{"{op}":[{node}]}}"#);
        // Longer than the window it is no narrower than no span.
        let query = near(&node, 1 + rng.below(20));
        let (found, wider) = (ids(&segment, &query), ids(&whole, &node));
        // Where a unit ends, zeros seem to follow, and to be before its start.
        let zeros = tokens.iter().any(|token| token[0] == 0 || token.last() == Some(&0));
        assert!(zeros || found.iter().all(|id| wider.contains(id)), "round {round}: {query}");
        for id in corpus.direct(&Query::from_json(&query).unwrap()) {
            assert!(found.contains(&(id - 99)), "round {round}: {} lost by {query}", id - 99);
        }
    }
}

/// Strings of 255, 256 and 257 bytes across cuts that follow from the
/// content, as far to either side as they go.
#[test]
fn strings_planted_across_content_defined_cuts_are_found() {
    let chunking = Chunking::default();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut files, mut planted) = (Vec::new(), Vec::new());
    for round in 0..27 {
        let len = [255, 256, 257][round % 3];
        // All but one byte before the cut, all but one after, or anywhere between.
        let before = [len - 1, 1, 1 + rng.next() as usize % (len - 1)][round / 3 % 3];
        let mut file = rng.bytes(60_000);
        // A chunk long enough for the cut to depend on its last bytes alone.
        let (mut start, mut cut) = (0, 0);
        while cut - start < 4200 {
            start = cut;
            cut += chunking.cut(&file[cut..]).unwrap();
        }
        let at = cut - before;
        // Writing the string moves the cut. Try strings, and bytes for the
        // rest of what the cut depends on, until it is there again.
        loop {
            let middle = rng.bytes(len - 8);
            let string = [format!("<{round:03}").as_bytes(), &middle, b"END>"].concat();
            file[at..at + len].copy_from_slice(&string);
            for byte in file.iter_mut().take(at).skip(cut - 64) {
                *byte = rng.next() as u8;
            }
            if chunking.cut(&file[start..]) == Some(cut - start) {
                break;
            }
        }
        planted.push((file[at..at + len].to_vec(), before));
        files.push(file);
    }
    let (_corpus, segment) = chunked(&files, chunking);
    for (i, (string, before)) in planted.iter().enumerate() {
        let (id, len) = (1 + i as u64, string.len());
        assert_eq!(ids(&segment, &near(&lit(string), len)), [id], "string {i}, {len} bytes");
        // Its two ends alone, as near as the whole string is long.
        let ends = format!(r#"{{"and":[{},{}]}}"#, lit(&string[..4]), lit(&string[len - 4..]));
        assert_eq!(ids(&segment, &near(&ends, len)), [id], "ends of string {i}");
        // A window too short for the string loses it only at the extreme splits.
        let lost = len == 257 && [1, 256].contains(before);
        assert_eq!(ids(&segment, &near(&ends, 256)).is_empty(), lost, "string {i} from {before}");
    }
}

/// `data` as checksummed zstd frames of `frame` bytes.
fn stored(data: &[u8], frame: usize) -> Vec<u8> {
    let mut out = Vec::new();
    for part in data.chunks(frame) {
        let mut encoder = zstd::Encoder::new(&mut out, 1).unwrap();
        encoder.include_checksum(true).unwrap();
        std::io::Write::write_all(&mut encoder, part).unwrap();
        encoder.finish().unwrap();
    }
    out
}

/// Stored samples are cut and indexed as the bytes they hold.
#[test]
fn stored_samples_are_chunked_as_their_content() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let shared = rng.bytes(60_000);
    // Chunks shared with earlier files, in and out of their order there.
    let files = [
        shared.clone(),
        [rng.bytes(9000), shared[20_000..].to_vec(), shared[..30_000].to_vec()].concat(),
        [&shared[40_000..], &rng.bytes(5000)[..], &shared[..50_000]].concat(),
    ];
    let (mut corpus, raw) = chunked(&files, Chunking::default());
    let raw = raw.units().unwrap();
    for ((_, path, form), data) in corpus.inputs.iter_mut().zip(&files) {
        std::fs::write(path, stored(data, 7000)).unwrap();
        *form = Form::Zstd;
    }
    let chunking = Some(Chunking::default());
    let units = corpus.build("stored", &BuildOptions { chunking, ..Default::default() });
    let units = units.units().unwrap();
    assert_eq!((units.count, units.unique_bytes), (raw.count, raw.unique_bytes));
    assert!(units.unique_bytes < 150_000 && units.input_bytes == 214_000, "{units:?}");
}
