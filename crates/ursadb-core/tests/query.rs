use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;
use ursadb_core::{
    select, select_count, Builder, Error, FileEntry, Kind, Query, Segment, SegmentWriter, CAP_ALL,
    CAP_G3, CAP_G4, CAP_SIZE, CAP_W4,
};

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

fn build_segment(files: &[(u64, Vec<u8>)], caps: u32) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut builder = Builder::new(caps, None);
    for (catalog_id, data) in files {
        builder.add(*catalog_id, data).unwrap();
    }
    builder.finish(&path).unwrap();
    (dir, path)
}

fn header_len(bytes: &[u8]) -> usize {
    32 + 24 * u16::from_le_bytes([bytes[10], bytes[11]]) as usize + 8
}

fn reseal(bytes: &mut [u8]) {
    let header_len = header_len(bytes);
    for entry in (32..header_len - 8).step_by(24) {
        let offset = u64::from_le_bytes(bytes[entry + 8..entry + 16].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(bytes[entry + 16..entry + 24].try_into().unwrap()) as usize;
        if let Some(section) = offset.checked_add(len).and_then(|end| bytes.get(offset..end)) {
            let crc = crc32c::crc32c(section);
            bytes[entry + 4..entry + 8].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let crc = crc32c::crc32c(&bytes[..header_len - 4]);
    bytes[header_len - 4..header_len].copy_from_slice(&crc.to_le_bytes());
}

fn q(json: &str) -> Query {
    Query::from_json(json).unwrap()
}

fn ids(segments: &[&Segment], json: &str) -> Vec<u64> {
    let res = select(segments, &q(json), None).unwrap();
    assert!(res.complete);
    res.ids
}

#[test]
fn count_matches_in_disjoint_segments() {
    let (_a, a) = build_segment(&[(100, b"abcd".to_vec()), (2, b"xy".to_vec())], CAP_ALL);
    let (_b, b) = build_segment(&[(9, b"abcdz".to_vec()), (5, vec![])], CAP_ALL);
    let segments = [&Segment::open(&a).unwrap(), &Segment::open(&b).unwrap()];
    for json in [r#""all""#, r#"{"lit":"61626364"}"#, r#"{"filesize_lt":2}"#, r#"{"lit":"78797a"}"#]
    {
        assert_eq!(
            select_count(&segments, &q(json), None).unwrap(),
            (ids(&segments, json).len() as u64, true)
        );
    }
    assert_eq!(select_count(&segments, &Query::All, Some(Instant::now())).unwrap(), (0, false));
}

/// The exact per-file model: the grams a file has, as the segment indexes them.
struct FileModel {
    catalog_id: u64,
    size: u64,
    g4: BTreeSet<u32>,
    w4: BTreeSet<u32>,
    g3: BTreeSet<u32>,
}

fn w4_keys(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    data.windows(8)
        .filter(|w| (0..4).all(|i| w[2 * i + 1] == 0 && (0x20..=0x7e).contains(&w[2 * i])))
        .map(|w| u32::from_be_bytes([w[0], w[2], w[4], w[6]]))
}

impl FileModel {
    fn from_bytes(catalog_id: u64, data: &[u8]) -> Self {
        let g4 = data.windows(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect();
        let w4 = w4_keys(data).collect();
        let g3 = data.windows(3).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]])).collect();
        Self { catalog_id, size: data.len() as u64, g4, w4, g3 }
    }

    fn matches(&self, query: &Query) -> bool {
        match query {
            Query::All => true,
            Query::Size(ranges) => ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&self.size)),
            Query::Lit(lit) => match lit.len() {
                0..=2 => true,
                3 => self.g3.contains(&u32::from_be_bytes([0, lit[0], lit[1], lit[2]])),
                _ => {
                    lit.windows(4)
                        .all(|w| self.g4.contains(&u32::from_be_bytes(w.try_into().unwrap())))
                        && w4_keys(lit).all(|key| self.w4.contains(&key))
                }
            },
            Query::And(args) => args.iter().all(|q| self.matches(q)),
            Query::Or(args) => args.iter().any(|q| self.matches(q)),
            Query::Min(min, args) => args.iter().filter(|q| self.matches(q)).count() >= *min,
            // These segments are not chunked.
            Query::Near(inner, _) => self.matches(inner),
        }
    }
}

/// Expected candidates come from mquery's exact per-file model
/// (tools/coverage/model.py) run on the same files and IR.
#[test]
fn golden_translator_ir_matches_exact_model() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/golden.json");
    let golden: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let hex = |s: &str| -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    };
    let files: Vec<(u64, Vec<u8>)> = golden["files"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, f)| (i as u64, hex(f.as_str().unwrap())))
        .collect();
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();
    for case in golden["cases"].as_array().unwrap() {
        let query = Query::from_value(&case["ir"]).unwrap();
        let expected: Vec<u64> =
            case["ids"].as_array().unwrap().iter().map(|id| id.as_u64().unwrap()).collect();
        let res = select(&[&seg], &query, None).unwrap();
        assert!(res.complete);
        assert_eq!(res.ids, expected, "{}", case["ir"]);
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
fn literal_grams_follow_segment_capabilities() {
    let files =
        vec![(10, b"abcdefgh".to_vec()), (20, b"abcd----efgh".to_vec()), (30, b"abc".to_vec())];
    let wide_scattered =
        vec![(1, b"h\0e\0l\0l\0o\0".to_vec()), (2, b"h\0e\0l\0X\0l\0l\0o\0".to_vec())];
    let hello = r#"{"lit":"680065006c006c006f00"}"#;
    let open = |files: &[(u64, Vec<u8>)], caps| {
        let (dir, path) = build_segment(files, caps);
        (dir, Segment::open(&path).unwrap())
    };

    let (_d, seg) = open(&files, CAP_ALL);
    assert_eq!(ids(&[&seg], r#"{"lit":"616263646566"}"#), [10]);
    assert_eq!(ids(&[&seg], r#"{"lit":"616263"}"#), [10, 20, 30]);

    // Without g4 a 4+ byte literal widens; it never falls back to g3.
    let (_d, seg) = open(&files, CAP_G3);
    assert_eq!(ids(&[&seg], r#"{"lit":"61626364"}"#), [10, 20, 30]);

    // Without g3 a 3-byte literal widens.
    let (_d, seg) = open(&files, CAP_G4 | CAP_W4 | CAP_SIZE);
    assert_eq!(ids(&[&seg], r#"{"lit":"78797a"}"#), [10, 20, 30]);

    // w4 rejects a file that has every g4 gram but not the wide window.
    let (_d, seg) = open(&wide_scattered, CAP_ALL);
    assert_eq!(ids(&[&seg], hello), [1]);
    let (_d, seg) = open(&wide_scattered, CAP_G4 | CAP_G3 | CAP_SIZE);
    assert_eq!(ids(&[&seg], hello), [1, 2]);

    // Without the size column, size bounds widen.
    let (_d, seg) = open(&files, CAP_ALL & !CAP_SIZE);
    assert_eq!(ids(&[&seg], r#"{"filesize_lt":1}"#), [10, 20, 30]);
}

/// A packed file is listed under one g4 gram in eight, and must be found by
/// those and its g3 and w4 grams.
#[test]
fn a_packed_file_is_asked_for_the_grams_it_has() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let any: Vec<u8> = (0..=255).collect();
    let mut packed = rng.bytes(1 << 20, &any);
    packed.extend(b"needle__h\0e\0l\0l\0o\0");
    let small = b"a needle and a noodle".to_vec();
    let mut files = vec![(10, small), (20, packed), (30, b"needles".to_vec())];
    let sampled = |lit: &[u8; 4]| u32::from_be_bytes(*lit).wrapping_mul(0x9e37_79b9) >> 29 == 0;
    // 4 bytes the file has not, with both of their g3 grams in it.
    let bytes = files[1].1.clone();
    let (mut g3, mut g4) = (HashSet::new(), HashSet::new());
    g3.extend(bytes.windows(3));
    g4.extend(bytes.windows(4));
    let split = |wanted: bool| {
        bytes
            .windows(3)
            .flat_map(|w| (0..=255).map(move |last| [w[0], w[1], w[2], last]))
            .find(|lit| !g4.contains(&lit[..]) && g3.contains(&lit[1..]) && sampled(lit) == wanted)
            .unwrap()
    };
    let absent = bytes
        .windows(3)
        .flat_map(|w| (0..=255).map(move |last| [w[0], w[1], w[2], last]))
        .find(|lit| !g3.contains(&lit[1..]))
        .unwrap();
    let hex = |lit: &[u8]| {
        let digits: String = lit.iter().map(|b| format!("{b:02x}")).collect();
        format!(r#"{{"lit":"{digits}"}}"#)
    };
    let (needle, needles) = (hex(b"needle"), hex(b"needles"));
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();
    for (query, expected) in [
        (needle.clone(), &[10, 20, 30][..]),
        (needles.clone(), &[30]),
        (hex(&absent[1..]), &[]),
        (hex(b"edl"), &[10, 20, 30]),
        (hex(b"h\0e\0l\0l\0o\0"), &[20]),
        (hex(b"h\0e\0l\0l\0q\0"), &[]),
        (hex(&split(false)), &[20]),
        (hex(&split(true)), &[]),
        (hex(&absent), &[]),
        // One file by its g4 grams and the other by its g3 grams.
        (format!(r#"{{"and":[{needle},{{"size":[[10,9999999]]}}]}}"#), &[10, 20]),
        (format!(r#"{{"or":[{needles},{}]}}"#, hex(b"noodle")), &[10, 30]),
        (format!(r#"{{"min":2,"of":[{needle},{needles},{}]}}"#, hex(b"noodle")), &[10, 30]),
    ] {
        assert_eq!(ids(&[&seg], &query), expected, "{query}");
        let count = select_count(&[&seg], &q(&query), None).unwrap().0;
        assert_eq!(count, expected.len() as u64, "{query}");
    }
    // Without packed files, the others are found the same.
    files.remove(1);
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();
    assert_eq!(ids(&[&seg], &needle), [10, 30]);
}

#[test]
fn multi_segment_sorted_and_deduped() {
    let (_d1, p1) = build_segment(&[(50, b"alpha1".to_vec()), (10, b"beta1".to_vec())], CAP_ALL);
    let (_d2, p2) = build_segment(&[(30, b"alpha2".to_vec()), (10, b"alpha1".to_vec())], CAP_ALL);
    let s1 = Segment::open(&p1).unwrap();
    let ursadb = Segment::open(&p2).unwrap();
    let json = r#"{"or":[{"and":[{"lit":"616c706861"},{"size":[[6,100]]}]},
        {"min":2,"of":[{"lit":"62657461"},{"lit":"657461"}]}]}"#;
    assert_eq!(ids(&[&s1, &ursadb], json), [10, 30, 50]);
}

#[test]
fn maps_sparse_candidates_across_batches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let count = 8_192;
    let local: Vec<_> = (0..count).filter(|&id| id < 1024 || id % 2 == 0 && id > 1536).collect();
    let catalog_id = |id| u64::MAX - u64::from(id) / 2;
    let mut writer = SegmentWriter::create(&path, CAP_G4, None, count).unwrap();
    writer.push(Kind::G4, u32::from_be_bytes(*b"abcd"), &local).unwrap();
    writer
        .finish((0..count).map(|id| FileEntry {
            catalog_id: catalog_id(id),
            size: 4,
            sha256: [0; 32],
        }))
        .unwrap();
    let segment = Segment::open(&path).unwrap();
    let want: BTreeSet<_> = local.into_iter().map(catalog_id).collect();
    assert_eq!(ids(&[&segment], r#"{"lit":"61626364"}"#), want.into_iter().collect::<Vec<_>>());
}

fn gen_query(rng: &mut Rng, depth: usize, tokens: &[&[u8]]) -> Query {
    if depth == 0 || rng.next().is_multiple_of(3) {
        return match rng.next() % 5 {
            0 => Query::All,
            1 => Query::Lit(tokens[rng.next() as usize % tokens.len()].to_vec()),
            2 => {
                let len = (rng.next() % 7) as usize;
                Query::Lit(rng.bytes(len, b"ab\x00\xff"))
            }
            3 => {
                let len = (rng.next() % 6) as usize;
                Query::Lit(rng.bytes(len, b"ab ").iter().flat_map(|&c| [c, 0]).collect())
            }
            _ => {
                let ranges = (0..rng.next() % 3)
                    .map(|_| {
                        let lo = rng.next() % 300;
                        (lo, lo + rng.next() % 200)
                    })
                    .collect();
                Query::Size(ranges)
            }
        };
    }
    let count = 1 + (rng.next() % 3) as usize;
    let args: Vec<Query> = (0..count).map(|_| gen_query(rng, depth - 1, tokens)).collect();
    match rng.next() % 3 {
        0 => Query::And(args),
        1 => Query::Or(args),
        _ => Query::Min(1 + rng.next() as usize % count, args),
    }
}

#[test]
fn property_matches_bruteforce_gram_model() {
    let mut rng = Rng(0x517c_c1b7_2722_0a95);
    let any: Vec<u8> = (0..=255).collect();
    let mut files: Vec<(u64, Vec<u8>)> =
        (0..=8).map(|len| (1000 + len as u64, rng.bytes(len, &any))).collect();
    for i in 0..30 {
        let cid = 2000 + (i as u64) * 3;
        let mut data = rng.bytes(30 + (i % 7) * 25, b"abcde");
        if i.is_multiple_of(2) {
            data.extend(b"w\0i\0d\0e\0\x1f\0t\0e\0x\0t\0");
        }
        if i.is_multiple_of(3) {
            data.insert(0, 0x7f);
            data.extend(b"w\0i\0d\0e\0");
        }
        files.push((cid, data));
    }

    let (_d_all, p_all) = build_segment(&files, CAP_ALL);
    let mid = files.len() / 2;
    let (_d_left, p_left) = build_segment(&files[..mid], CAP_ALL);
    let (_d_right, p_right) = build_segment(&files[mid..], CAP_ALL);
    let seg_all = Segment::open(&p_all).unwrap();
    let seg_left = Segment::open(&p_left).unwrap();
    let seg_right = Segment::open(&p_right).unwrap();

    let models: Vec<FileModel> =
        files.iter().map(|(cid, data)| FileModel::from_bytes(*cid, data)).collect();
    let tokens: &[&[u8]] = &[
        b"",
        b"a",
        b"ab",
        b"abc",
        b"abcd",
        b"abcde",
        b"w\0i\0d\0e\0",
        b"\0w\0i\0d\0e\0",
        b"t\0e\0x\0t\0",
        b"w\0i\0",
        b"de\x1f\x7f",
        b"missing_gram",
    ];

    for round in 0..400 {
        let query = gen_query(&mut rng, 3, tokens);
        let mut expected: Vec<u64> =
            models.iter().filter(|m| m.matches(&query)).map(|m| m.catalog_id).collect();
        expected.sort_unstable();
        expected.dedup();

        let single = select(&[&seg_all], &query, None).unwrap();
        assert!(single.complete);
        assert_eq!(single.ids, expected, "round {round} single: {query:?}");

        let split = select(&[&seg_left, &seg_right], &query, None).unwrap();
        assert!(split.complete);
        assert_eq!(split.ids, expected, "round {round} split: {query:?}");
    }
}

#[test]
fn deadline_returns_incomplete() {
    let files = vec![(1, b"abcdef".to_vec()), (2, b"ghijkl".to_vec())];
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();

    let res = select(&[&seg], &q(r#"{"lit":"616263646566"}"#), Some(Instant::now())).unwrap();
    assert!(!res.complete);
}

#[test]
fn unknown_version_and_required_capability_are_refused() {
    let (_dir, path) = build_segment(&[(1, b"abcdef".to_vec())], CAP_ALL);
    let good = std::fs::read(&path).unwrap();

    let open_bytes = |bytes: &[u8]| {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("seg");
        std::fs::write(&p, bytes).unwrap();
        Segment::open(&p)
    };

    let mut bad_ver = good.clone();
    bad_ver[8..10].copy_from_slice(&2u16.to_le_bytes());
    reseal(&mut bad_ver);
    assert!(matches!(open_bytes(&bad_ver), Err(Error::UnsupportedVersion(2))));

    let mut bad_cap = good.clone();
    bad_cap[13] |= 0x80;
    reseal(&mut bad_cap);
    assert!(matches!(open_bytes(&bad_cap), Err(Error::UnknownCapabilities(0x8000))));

    // Optional capability bit in high 16 bits is accepted.
    let mut opt_cap = good;
    opt_cap[14] |= 1;
    reseal(&mut opt_cap);
    let seg = open_bytes(&opt_cap).unwrap();
    let res = select(&[&seg], &q(r#"{"lit":"616263646566"}"#), None).unwrap();
    assert!(res.complete);
    assert_eq!(res.ids, [1]);
}

#[test]
fn bytes_touched_counts_the_pages_a_cold_read_needs() {
    let mut rng = Rng(7);
    let files: Vec<_> =
        (0..3000).map(|i| (i, rng.bytes(1024 + i as usize % 512, b"abcdefgh"))).collect();
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();
    // SAFETY: _SC_PAGESIZE is a valid selector and takes no pointers.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    // The bytes of the pages a section spans; sections are not page aligned.
    let pages_of = |name: &str| {
        let index = ursadb_core::SECTION_NAMES.iter().position(|n| *n == name).unwrap();
        let section = seg.sections()[index].unwrap();
        let (from, to) = (section.offset / page, (section.offset + section.len).div_ceil(page));
        ((to - from) * page) as u64
    };
    let touched = |json: &str| select(&[&seg], &q(json), None).unwrap().bytes_touched;

    // Every file reads every catalog id and nothing else.
    assert_eq!(touched(r#""all""#), pages_of("file ids"));
    // A size filter no file passes reads every size and no catalog id.
    assert_eq!(touched(r#"{"size":[[1,1]]}"#), pages_of("sizes"));

    // A literal reads a root, mid node and block, the list and the catalog
    // ids of its files: a few pages, far less than the segment.
    let hit = select(&[&seg], &q(r#"{"lit":"61626364"}"#), None).unwrap();
    assert!(!hit.ids.is_empty());
    assert!(hit.bytes_touched > 0 && hit.bytes_touched.is_multiple_of(page as u64));
    let lists = pages_of("g4 postings");
    assert!(hit.bytes_touched <= pages_of("file ids") + lists, "{}", hit.bytes_touched);
    assert!(hit.bytes_touched * 4 < seg.byte_len() as u64, "{}", hit.bytes_touched);
    // A gram no file has stops in the directory.
    let miss = touched(r#"{"lit":"7a7a7a7a"}"#);
    assert!(miss > 0 && miss < hit.bytes_touched, "{miss}");
    // A segment given twice is read once.
    let both = select(&[&seg, &seg], &q(r#""all""#), None).unwrap();
    assert_eq!(both.bytes_touched, pages_of("file ids"));
}

#[test]
fn missing_gram_in_batch_skips_posting_tags() {
    // The two keys share a directory block. Enough posting data puts the
    // first key's tag on a different page from that block.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut writer = SegmentWriter::create(&path, CAP_G4, None, 1).unwrap();
    for gram in (0..65536).step_by(2) {
        writer.push(Kind::G4, gram, &[0]).unwrap();
    }
    writer.finish([FileEntry { catalog_id: 1, size: 0, sha256: [0; 32] }]).unwrap();
    let segment = Segment::open(&path).unwrap();
    let select = |ir| select(&[&segment], &q(ir), None).unwrap();
    let miss = select(r#"{"lit":"00000001"}"#);
    let batch = select(r#"{"and":[{"lit":"00000000"},{"lit":"00000001"}]}"#);
    assert!(batch.complete && batch.ids.is_empty());
    assert_eq!(batch.bytes_touched, miss.bytes_touched);
}
