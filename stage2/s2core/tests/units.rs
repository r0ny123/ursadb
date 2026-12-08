//! Chunked segments: what the builders write and what queries find in it.
//!
//! The one rule: a file that holds what a query asks for is always among
//! the candidates. A chunked segment may only leave out files that a
//! segment of whole files would leave out too, or, inside a `near`, files
//! that do not hold the bytes close enough together.

use s2core::{
    build, compact, select, BuildOptions, Builder, Chunking, Error, Kind, Query, Segment, CAP_ALL,
    CAP_UNITS,
};
use std::path::{Path, PathBuf};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn bytes(&mut self, len: usize, alphabet: &[u8]) -> Vec<u8> {
        (0..len).map(|_| alphabet[self.next() as usize % alphabet.len()]).collect()
    }
}

/// Cuts every 1024 bytes, whatever the content, so a test knows where.
fn fixed() -> Chunking {
    Chunking::new(1024, 1024, 1024, 256).unwrap()
}

/// Builds `files` (catalog ids from 1) with both builders, checks that they
/// agree and that the segment verifies, and opens it.
fn chunked(dir: &Path, files: &[Vec<u8>], chunking: Chunking) -> Segment {
    let reference = dir.join("reference");
    let _ = std::fs::remove_file(&reference);
    let mut builder = Builder::chunked(CAP_ALL, None, chunking).unwrap();
    for (i, data) in files.iter().enumerate() {
        builder.add(1 + i as u64, data).unwrap();
    }
    builder.finish(&reference).unwrap();
    let inputs: Vec<(u64, PathBuf, bool)> = files
        .iter()
        .enumerate()
        .map(|(i, data)| {
            let path = dir.join(format!("file{i}"));
            std::fs::write(&path, data).unwrap();
            (1 + i as u64, path, false)
        })
        .collect();
    let path = dir.join("segment");
    for (workers, run_bytes, fan_in) in [(3, 1 << 12, 2), (1, 128 << 20, 256)] {
        let _ = std::fs::remove_file(&path);
        let chunking = Some(chunking);
        let options = BuildOptions { workers, run_bytes, fan_in, chunking, ..Default::default() };
        build(&path, dir, &inputs, &options).unwrap();
        assert!(
            std::fs::read(&path).unwrap() == std::fs::read(&reference).unwrap(),
            "{workers} workers: the parallel build differs from the reference"
        );
    }
    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    assert_ne!(segment.capabilities() & CAP_UNITS, 0);
    segment
}

/// The same files as a segment of whole files.
fn whole(dir: &Path, files: &[Vec<u8>]) -> Segment {
    let path = dir.join("whole");
    let mut builder = Builder::new(CAP_ALL, None);
    for (i, data) in files.iter().enumerate() {
        builder.add(1 + i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    Segment::open(&path).unwrap()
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

fn ids(segment: &Segment, ir: &str) -> Vec<u64> {
    let result = select(&[segment], &Query::from_json(ir).unwrap(), None).unwrap();
    assert!(result.complete);
    result.ids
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
    let dir = tempfile::tempdir().unwrap();
    let pattern = pattern(256);
    // Every gram of the pattern, but its two ends five chunks apart.
    let decoy = [b"ABCDQQQQ".as_slice(), &[b'x'; 5000], b"QQQQWXYZ"].concat();
    let files = [
        planted(3000, &pattern, 1024 - 255), // all but the last byte before the cut
        planted(3000, &pattern, 1024 - 1),   // all but the first byte after it
        planted(3000, &pattern, 1100),       // inside one chunk
        decoy,
    ];
    let segment = chunked(dir.path(), &files, fixed());
    let query = near(&lit(&pattern), 256);
    assert_eq!(ids(&segment, &query), [1, 2, 3]);
    let ends = format!(r#"{{"and":[{},{}]}}"#, lit(b"ABCDQQQQ"), lit(b"QQQQWXYZ"));
    assert_eq!(ids(&segment, &near(&ends, 256)), [1, 2, 3]);
    // Without `near`, and where the segment is not chunked, the grams may be anywhere.
    assert_eq!(ids(&segment, &lit(&pattern)), [1, 2, 3, 4]);
    assert_eq!(ids(&whole(dir.path(), &files), &query), [1, 2, 3, 4]);
}

#[test]
fn a_span_longer_than_the_window_is_not_looked_for_in_units() {
    let dir = tempfile::tempdir().unwrap();
    let pattern = pattern(257);
    // Split 256 + 1 and 1 + 256: no chunk and no seam holds both ends.
    let files = [planted(3000, &pattern, 1024 - 256), planted(3000, &pattern, 1024 - 1)];
    let segment = chunked(dir.path(), &files, fixed());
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
    let segment = chunked(dir.path(), &shorter, fixed());
    assert_eq!(ids(&segment, &near(&ends, 256)), [1, 2]);
}

#[test]
fn a_shared_chunk_or_seam_counts_for_every_file_it_is_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let (a, b, c) = (rng.bytes(1024, b"ab"), rng.bytes(1024, b"cd"), rng.bytes(1024, b"ef"));
    let across = [&a[1000..], &b[..40]].concat();
    let files = [[a.clone(), b.clone()].concat(), [a, b.clone(), c].concat(), b];
    let segment = chunked(dir.path(), &files, fixed());
    // a, b and their seam; then c and its seam with b. The third file adds nothing.
    let units = segment.units().unwrap();
    assert_eq!((units.count, units.input_bytes, units.unique_bytes), (5, 6144, 3072));
    assert_eq!(ids(&segment, &near(&lit(&across), 64)), [1, 2]);
    assert_eq!(ids(&segment, &near(&lit(&across[24..]), 40)), [1, 2, 3]);
}

#[test]
fn files_too_short_for_a_gram_stay_candidates() {
    let dir = tempfile::tempdir().unwrap();
    let files = [Vec::new(), b"OK".to_vec(), b"WXYZ".to_vec(), b"ABCDxWXYZ".to_vec()];
    let segment = chunked(dir.path(), &files, Chunking::default());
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
    let dir = tempfile::tempdir().unwrap();
    let apart = [b"ABCD".as_slice(), &[b'x'; 40_000], b"WXYZ"].concat();
    let files = [apart, planted(3000, b"ABCD", 7), planted(3000, b"WXYZ", 2990)];
    let segment = chunked(dir.path(), &files, Chunking::default());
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

/// Files of a few words in random order, so that grams repeat across
/// chunks and files, with some content shared between files.
fn corpus(rng: &mut Rng) -> Vec<Vec<u8>> {
    let words: [&[u8]; 8] =
        [b"alpha", b"beta", b"gamma", b"w\0i\0d\0e\0", b"\0\0\0\0", b"xyz", b"q", b"\xff\xfe"];
    let text = |rng: &mut Rng, count: usize| -> Vec<u8> {
        (0..count).flat_map(|_| words[rng.next() as usize % words.len()].to_vec()).collect()
    };
    let shared = text(rng, 300);
    let mut files = vec![Vec::new(), b"q".to_vec(), shared.clone()];
    for i in 0..24 {
        let mut file = text(rng, 20 + 40 * (i % 5));
        if i % 3 == 0 {
            file.extend(&shared[..600 + 10 * i]);
            file.extend(text(rng, 30));
        }
        files.push(file);
    }
    files
}

fn gen_local(rng: &mut Rng, depth: usize, tokens: &[Vec<u8>]) -> String {
    if depth == 0 || rng.next().is_multiple_of(2) {
        return lit(&tokens[rng.next() as usize % tokens.len()]);
    }
    let args: Vec<_> = (0..1 + rng.next() % 3).map(|_| gen_local(rng, depth - 1, tokens)).collect();
    let op = if rng.next().is_multiple_of(2) { "and" } else { "or" };
    format!(r#"{{"{op}":[{}]}}"#, args.join(","))
}

fn gen_query(rng: &mut Rng, depth: usize, tokens: &[Vec<u8>]) -> String {
    if depth == 0 || rng.next().is_multiple_of(3) {
        return match rng.next() % 4 {
            0 => r#""all""#.into(),
            1 => format!(r#"{{"size":[[{},{}]]}}"#, rng.next() % 300, 300 + rng.next() % 3000),
            // A span of more than the window is no narrower than no span.
            2 => near(&gen_local(rng, 2, tokens), 17 + (rng.next() % 100) as usize),
            _ => gen_local(rng, 1, tokens),
        };
    }
    let count = 1 + (rng.next() % 3) as usize;
    let args: Vec<_> = (0..count).map(|_| gen_query(rng, depth - 1, tokens)).collect();
    match rng.next() % 3 {
        0 => format!(r#"{{"and":[{}]}}"#, args.join(",")),
        1 => format!(r#"{{"or":[{}]}}"#, args.join(",")),
        _ => format!(r#"{{"min":{},"of":[{}]}}"#, 1 + rng.next() as usize % count, args.join(",")),
    }
}

/// Whether some `span` consecutive bytes of `file` hold what `node` asks for.
fn holds_within(node: &Query, file: &[u8], span: usize) -> bool {
    fn holds(node: &Query, window: &[u8]) -> bool {
        match node {
            Query::Lit(lit) => lit.is_empty() || window.windows(lit.len()).any(|w| w == &lit[..]),
            Query::And(args) => args.iter().all(|arg| holds(arg, window)),
            Query::Or(args) => args.iter().any(|arg| holds(arg, window)),
            _ => unreachable!(),
        }
    }
    (0..file.len().max(1)).any(|at| holds(node, &file[at..file.len().min(at + span)]))
}

#[test]
fn queries_never_lose_a_file_that_whole_files_or_near_bytes_find() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x517c_c1b7_2722_0a95);
    let files = corpus(&mut rng);
    // Short chunks, so that most strings cross cuts somewhere.
    let chunking = Chunking::new(15, 32, 96, 16).unwrap();
    let segment = chunked(dir.path(), &files, chunking);
    let whole = whole(dir.path(), &files);
    assert!(segment.units().unwrap().count > 400);

    // Pieces of the files themselves, which are sure to occur, and others.
    let mut tokens: Vec<Vec<u8>> = vec![b"alphabeta".to_vec(), b"zzzz".to_vec(), b"xy".to_vec()];
    for _ in 0..60 {
        let file = &files[3 + rng.next() as usize % (files.len() - 3)];
        let len = 1 + rng.next() as usize % 16;
        let at = rng.next() as usize % (file.len() - len);
        tokens.push(file[at..at + len].to_vec());
    }
    for round in 0..600 {
        // Outside `near`, a chunked segment finds every file that one of
        // whole files does. It may find more: not every list is worth reading.
        let query = gen_query(&mut rng, 3, &tokens);
        let (found, exact) = (ids(&segment, &query), ids(&whole, &query));
        assert!(exact.iter().all(|id| found.contains(id)), "round {round}: {query}");

        // Inside, it may leave files out, but none that hold the bytes
        // within the span, and it adds none.
        let node = gen_local(&mut rng, 2, &tokens);
        let span = 1 + rng.next() as usize % 16;
        let found = ids(&segment, &near(&node, span));
        let unbounded = ids(&whole, &node);
        let parsed = Query::from_json(&node).unwrap();
        for (i, file) in files.iter().enumerate() {
            let id = 1 + i as u64;
            assert!(
                !holds_within(&parsed, file, span) || found.contains(&id),
                "round {round}: file {id} lost by {node} within {span}"
            );
        }
        assert!(found.iter().all(|id| unbounded.contains(id)), "round {round}: {node}");
    }
}

/// A list of far more units than there are files left is not read, which
/// may keep files that it would have taken away, and loses none.
#[test]
fn a_long_list_of_units_may_be_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let lower: Vec<u8> = (b'a'..=b'z').collect();
    let mut common = |chunks: usize| -> Vec<u8> {
        (0..chunks).flat_map(|_| [b"COMM".to_vec(), rng.bytes(1020, &lower)].concat()).collect()
    };
    let files = [
        common(200),
        b"only RARE here".to_vec(),
        [b"RARE and ".to_vec(), common(1)].concat(),
        common(100),
    ];
    let segment = chunked(dir.path(), &files, fixed());
    let query = format!(r#"{{"and":[{},{}]}}"#, lit(b"RARE"), lit(b"COMM"));
    assert_eq!(ids(&whole(dir.path(), &files), &query), [3]);
    assert_eq!(ids(&segment, &query), [2, 3]);
    assert_eq!(ids(&segment, &lit(b"COMM")), [1, 3, 4]);
}

#[test]
fn every_gram_of_a_file_is_in_one_of_its_units() {
    let dir = tempfile::tempdir().unwrap();
    let files = corpus(&mut Rng(0x0dd5_eed5_0dd5_eed5));
    let segment = chunked(dir.path(), &files, Chunking::new(15, 32, 96, 16).unwrap());
    let whole = whole(dir.path(), &files);
    for kind in Kind::ALL {
        let mut cursor = whole.cursor(kind).unwrap();
        let mut grams = 0;
        while let Some((gram, list)) = cursor.next().unwrap() {
            let key = gram.to_be_bytes();
            let bytes: Vec<u8> = match kind {
                Kind::G4 => key.to_vec(),
                Kind::W4 => key.iter().flat_map(|&c| [c, 0]).collect(),
                Kind::G3 => key[1..].to_vec(),
            };
            let expected: Vec<u64> =
                list.to_vec().unwrap().iter().map(|&id| 1 + id as u64).collect();
            // A g4 literal of wide text asks for no w4 gram, and a w4 literal
            // for its g4 grams too, which only narrows it to the same files.
            assert_eq!(ids(&segment, &lit(&bytes)), ids(&whole, &lit(&bytes)), "{kind:?} {gram:x}");
            if kind != Kind::W4 {
                assert_eq!(ids(&segment, &lit(&bytes)), expected, "{kind:?} {gram:x}");
            }
            grams += 1;
        }
        assert!(grams > 0, "{kind:?}");
    }
}

/// Strings of 255, 256 and 257 bytes across cuts that follow from the
/// content, as far to either side as they go.
#[test]
fn strings_planted_across_content_defined_cuts_are_found() {
    let dir = tempfile::tempdir().unwrap();
    let chunking = Chunking::default();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let any: Vec<u8> = (0..=255).collect();
    let (mut files, mut planted) = (Vec::new(), Vec::new());
    for round in 0..27 {
        let len = [255, 256, 257][round % 3];
        // All but one byte before the cut, all but one after, or anywhere between.
        let before = [len - 1, 1, 1 + rng.next() as usize % (len - 1)][round / 3 % 3];
        let mut file = rng.bytes(60_000, &any);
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
            let middle = rng.bytes(len - 8, &any);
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
    let segment = chunked(dir.path(), &files, chunking);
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

/// Stored samples are cut, compared and indexed as the bytes they hold.
#[test]
fn stored_samples_are_chunked_as_their_content() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let any: Vec<u8> = (0..=255).collect();
    let shared = rng.bytes(60_000, &any);
    // Chunks shared with earlier files, in and out of their order there.
    let files = [
        shared.clone(),
        [rng.bytes(9000, &any), shared[20_000..].to_vec(), shared[..30_000].to_vec()].concat(),
        [&shared[40_000..], &rng.bytes(5000, &any)[..], &shared[..50_000]].concat(),
        rng.bytes(20_000, &any),
    ];
    let reference = dir.path().join("reference");
    let mut builder = Builder::chunked(CAP_ALL, None, Chunking::default()).unwrap();
    let mut inputs = Vec::new();
    for (i, data) in files.iter().enumerate() {
        builder.add(i as u64, data).unwrap();
        let path = dir.path().join(format!("file{i}"));
        let plain = i == 3;
        std::fs::write(&path, if plain { data.clone() } else { stored(data, 7000) }).unwrap();
        inputs.push((i as u64, path, !plain));
    }
    builder.finish(&reference).unwrap();
    let segment = dir.path().join("segment");
    let chunking = Some(Chunking::default());
    let options = BuildOptions { workers: 2, chunking, ..Default::default() };
    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
    let units = Segment::open(&segment).unwrap().units().unwrap();
    assert!(units.unique_bytes < 130_000 && units.input_bytes == 234_000, "{units:?}");
}

#[test]
fn damaged_unit_tables_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let files = [vec![b'a'; 1500], vec![b'b'; 1500]];
    let segment = chunked(dir.path(), &files, fixed());
    let section = segment.units().unwrap().section;
    let good = std::fs::read(dir.path().join("segment")).unwrap();
    let path = dir.path().join("damaged");
    let open = |bytes: &[u8]| {
        std::fs::write(&path, bytes).unwrap();
        Segment::open(&path)
    };
    // Sealed again after each change, so that only its meaning is wrong.
    let reseal = |bytes: &mut Vec<u8>| {
        let sections = u16::from_le_bytes([bytes[10], bytes[11]]) as usize;
        let at = (0..sections).map(|i| 32 + 24 * i).find(|&at| bytes[at] == 9).unwrap();
        let crc = crc32c::crc32c(&bytes[section.offset..section.offset + section.len]);
        bytes[at + 4..at + 8].copy_from_slice(&crc.to_le_bytes());
        let end = 32 + 24 * sections + 4;
        let crc = crc32c::crc32c(&bytes[..end]);
        bytes[end..end + 4].copy_from_slice(&crc.to_le_bytes());
    };
    let mut same = good.clone();
    reseal(&mut same);
    assert!(same == good);

    // The window is what queries trust: one a builder would refuse is refused.
    let mut bytes = good.clone();
    bytes[section.offset..section.offset + 4].copy_from_slice(&2000u32.to_le_bytes());
    reseal(&mut bytes);
    assert!(matches!(open(&bytes), Err(Error::Corrupt(_))));
    // A unit count that does not fit the section.
    let mut bytes = good.clone();
    bytes[section.offset + 16] += 1;
    reseal(&mut bytes);
    assert!(matches!(open(&bytes), Err(Error::Corrupt(_))));
    // A file the segment does not have: opened, since only `verify` reads
    // the table, and then an error where a query meets it.
    let mut bytes = good.clone();
    let last = section.offset + section.len - 4;
    bytes[last..last + 4].copy_from_slice(&7u32.to_le_bytes());
    reseal(&mut bytes);
    let damaged = open(&bytes).unwrap();
    assert!(matches!(damaged.verify(), Err(Error::Corrupt(_))));
    let query = Query::from_json(&lit(b"bbbb")).unwrap();
    assert!(matches!(select(&[&damaged], &query, None), Err(Error::Corrupt(_))));
    // Without the capability bit the section is one too many.
    let mut bytes = good.clone();
    bytes[12] &= !(CAP_UNITS as u8);
    reseal(&mut bytes);
    assert!(open(&bytes).is_err());
}

#[test]
fn chunked_segments_are_not_compacted() {
    let dir = tempfile::tempdir().unwrap();
    let segment = chunked(dir.path(), &[b"some file".to_vec()], Chunking::default());
    let result = compact(&dir.path().join("compacted"), dir.path(), &[segment]);
    assert!(matches!(result, Err(Error::Invalid(_))));
}

/// An interrupted chunked build carries on from its plan and its checkpoint.
#[test]
fn a_chunked_build_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let any: Vec<u8> = (0..=255).collect();
    let shared = rng.bytes(300_000, &any);
    let mut files = corpus(&mut rng);
    files.extend((0..4).map(|i| [rng.bytes(200_000, &any), shared[i * 1000..].to_vec()].concat()));
    let reference = dir.path().join("reference");
    let mut builder = Builder::chunked(CAP_ALL, None, Chunking::default()).unwrap();
    let mut inputs = Vec::new();
    for (i, data) in files.iter().enumerate() {
        builder.add(i as u64, data).unwrap();
        let path = dir.path().join(format!("file{i}"));
        std::fs::write(&path, data).unwrap();
        inputs.push((i as u64, path, false));
    }
    builder.finish(&reference).unwrap();

    let segment = dir.path().join("segment");
    let scratch = dir.path().join("s2-build-segment");
    let chunking = Some(Chunking::default());
    let options =
        BuildOptions { workers: 2, run_bytes: 1 << 18, fan_in: 4, chunking, ..Default::default() };
    // Nothing can be published over a dangling link: the build fails at the end.
    std::os::unix::fs::symlink("nowhere", &segment).unwrap();
    assert!(matches!(build(&segment, dir.path(), &inputs, &options), Err(Error::Io(_))));
    std::fs::remove_file(&segment).unwrap();
    assert!(scratch.join("checkpoint").exists() && scratch.join("units").exists());

    // Whole files are another build, and so is another way of cutting them.
    let other = Chunking::with_average(8192).ok();
    for chunking in [None, other] {
        let options = BuildOptions { chunking, ..options };
        assert!(matches!(build(&segment, dir.path(), &inputs, &options), Err(Error::Invalid(_))));
    }
    // A damaged plan is not used.
    let plan = std::fs::read(scratch.join("units")).unwrap();
    let mut damaged = plan.clone();
    damaged[30] ^= 1;
    std::fs::write(scratch.join("units"), damaged).unwrap();
    assert!(matches!(build(&segment, dir.path(), &inputs, &options), Err(Error::Invalid(_))));
    std::fs::write(scratch.join("units"), plan).unwrap();

    build(&segment, dir.path(), &inputs, &options).unwrap();
    assert!(std::fs::read(&segment).unwrap() == std::fs::read(&reference).unwrap());
    assert!(!scratch.exists());
}
