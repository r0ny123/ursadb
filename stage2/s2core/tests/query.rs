use s2core::{
    select, Builder, Error, Query, Segment, SizeOp, CAP_ALL, CAP_G3, CAP_G4, CAP_SIZE, CAP_W4,
};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Instant;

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
    let mut builder = Builder::new(caps);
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

struct FileModel {
    catalog_id: u64,
    size: u64,
    g4: BTreeSet<u32>,
    w4: BTreeSet<u32>,
    g3: BTreeSet<u32>,
}

impl FileModel {
    fn from_bytes(catalog_id: u64, data: &[u8]) -> Self {
        let g4 = data.windows(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect();
        let w4 = data
            .windows(8)
            .filter(|w| (0..4).all(|i| w[2 * i + 1] == 0 && (0x20..=0x7e).contains(&w[2 * i])))
            .map(|w| u32::from_be_bytes([w[0], w[2], w[4], w[6]]))
            .collect();
        let g3 = data.windows(3).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]])).collect();
        Self { catalog_id, size: data.len() as u64, g4, w4, g3 }
    }

    fn matches(&self, query: &Query) -> bool {
        match query {
            Query::All => true,
            Query::Filesize { cmp, value } => cmp.accepts(self.size, *value),
            Query::Literal { bytes, wide: false } => match bytes.len() {
                0..=2 => true,
                3 => self.g3.contains(&u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]])),
                _ => bytes
                    .windows(4)
                    .all(|w| self.g4.contains(&u32::from_be_bytes(w.try_into().unwrap()))),
            },
            Query::Literal { bytes, wide: true } => {
                if bytes.len() < 2 {
                    return true;
                }
                let raw: Vec<u8> = bytes.iter().flat_map(|&b| [b, 0]).collect();
                if bytes.len() < 4 {
                    return raw
                        .windows(4)
                        .all(|w| self.g4.contains(&u32::from_be_bytes(w.try_into().unwrap())));
                }
                let mut covered = vec![false; raw.len() - 3];
                let mut needed = vec![false; raw.len() - 3];
                for (i, win) in bytes.windows(4).enumerate() {
                    if win.iter().all(|&c| (0x20..=0x7e).contains(&c)) {
                        if !self.w4.contains(&u32::from_be_bytes(win.try_into().unwrap())) {
                            return false;
                        }
                        covered[2 * i..=2 * i + 4].fill(true);
                    } else {
                        needed[2 * i..=2 * i + 4].fill(true);
                    }
                }
                raw.windows(4).enumerate().all(|(j, w)| {
                    !needed[j]
                        || covered[j]
                        || self.g4.contains(&u32::from_be_bytes(w.try_into().unwrap()))
                })
            }
            Query::And { args } => args.iter().all(|q| self.matches(q)),
            Query::Or { args } => args.is_empty() || args.iter().any(|q| self.matches(q)),
            Query::MinOf { min, args } => {
                *min == 0
                    || args.is_empty()
                    || args.iter().filter(|q| self.matches(q)).count() >= *min
            }
        }
    }
}

#[test]
fn g4_exact_grams() {
    let files = vec![
        (10, b"abcdefgh".to_vec()),
        // Has "abcd" and "efgh" separately, missing "bcde"/"cdef"/"defg".
        (20, b"abcd----efgh".to_vec()),
        (30, b"abc".to_vec()),
    ];
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();

    let res = select(&[&seg], &Query::literal(b"abcdef"), None).unwrap();
    assert!(res.complete);
    assert_eq!(res.ids, [10]);

    let res = select(&[&seg], &Query::literal(b"abcd"), None).unwrap();
    assert_eq!(res.ids, [10, 20]);

    // 4+ byte literals must not use g3 when g4 is absent.
    let (_d2, p2) = build_segment(&files, CAP_G3);
    let g3_only = Segment::open(&p2).unwrap();
    let res = select(&[&g3_only], &Query::literal(b"abcd"), None).unwrap();
    assert_eq!(res.ids, [10, 20, 30]);
}

#[test]
fn w4_printable_and_raw_g4_fallback() {
    let mut odd_wide = vec![0xff];
    odd_wide.extend(b"wide".iter().flat_map(|&c| [c, 0]));
    let mixed: Vec<u8> = b"a\xb5cdef".iter().flat_map(|&c| [c, 0]).collect();
    // Has the 5 g4 windows of "wide" separately, without the contiguous w4 window.
    let scattered = b"w\0i\0--\0i\0d--i\0d\0--\0d\0e--d\0e\0".to_vec();
    let short_wide: Vec<u8> = b"xy".iter().flat_map(|&c| [c, 0]).collect();

    let files =
        vec![(1, odd_wide), (2, mixed), (3, scattered), (4, short_wide), (5, b"plain".to_vec())];
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();

    // Printable wide window uses w4 (rejects scattered g4s).
    let res = select(&[&seg], &Query::wide(b"wide"), None).unwrap();
    assert_eq!(res.ids, [1]);

    // Mixed printable + non-printable wide window uses g4 on non-printable + w4 on printable.
    let res = select(&[&seg], &Query::wide(b"a\xb5cdef"), None).unwrap();
    assert_eq!(res.ids, [2]);

    // Non-printable wide window falls back to g4 on raw bytes.
    let res = select(&[&seg], &Query::wide(b"a\xb5cd"), None).unwrap();
    assert_eq!(res.ids, [2]);

    // 2-char wide literal (4 raw bytes) uses g4.
    let res = select(&[&seg], &Query::wide(b"xy"), None).unwrap();
    assert_eq!(res.ids, [4]);

    // 1-char wide literal (2 raw bytes) widens to all files.
    let res = select(&[&seg], &Query::wide(b"x"), None).unwrap();
    assert_eq!(res.ids, [1, 2, 3, 4, 5]);
}

#[test]
fn g3_short_literals_only() {
    let files = vec![(100, b"xyz".to_vec()), (200, b"xy".to_vec()), (300, b"wxyz".to_vec())];
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();

    let res = select(&[&seg], &Query::literal(b"xyz"), None).unwrap();
    assert_eq!(res.ids, [100, 300]);

    // Shorter than 3 bytes yields no usable gram -> all files.
    let res = select(&[&seg], &Query::literal(b"xy"), None).unwrap();
    assert_eq!(res.ids, [100, 200, 300]);
    let res = select(&[&seg], &Query::literal(b""), None).unwrap();
    assert_eq!(res.ids, [100, 200, 300]);

    // Without CAP_G3, 3-byte literal widens to all files.
    let (_d2, p2) = build_segment(&files, CAP_G4 | CAP_W4 | CAP_SIZE);
    let no_g3 = Segment::open(&p2).unwrap();
    let res = select(&[&no_g3], &Query::literal(b"xyz"), None).unwrap();
    assert_eq!(res.ids, [100, 200, 300]);
}

#[test]
fn filesize_leaves_and_sound_widening() {
    let files = vec![
        (1, Vec::new()),
        (2, b"abcd".to_vec()),
        (3, b"abcdef".to_vec()),
        (4, b"abcdefgh".to_vec()),
    ];
    let (_dir, path) = build_segment(&files, CAP_ALL);
    let seg = Segment::open(&path).unwrap();

    assert_eq!(select(&[&seg], &Query::filesize(SizeOp::Eq, 0), None).unwrap().ids, [1]);
    assert_eq!(select(&[&seg], &Query::filesize(SizeOp::Lt, 6), None).unwrap().ids, [1, 2]);
    assert_eq!(select(&[&seg], &Query::filesize(SizeOp::Le, 6), None).unwrap().ids, [1, 2, 3]);
    assert_eq!(select(&[&seg], &Query::filesize(SizeOp::Gt, 6), None).unwrap().ids, [4]);
    assert_eq!(select(&[&seg], &Query::filesize(SizeOp::Ge, 6), None).unwrap().ids, [3, 4]);
    assert!(select(&[&seg], &Query::filesize(SizeOp::Lt, 0), None).unwrap().ids.is_empty());

    let combined = Query::and([
        Query::literal(b"abcd"),
        Query::filesize(SizeOp::Ge, 6),
        Query::filesize(SizeOp::Lt, 8),
    ]);
    assert_eq!(select(&[&seg], &combined, None).unwrap().ids, [3]);

    // Empty Or / And / MinOf(0) widen to all files.
    assert_eq!(select(&[&seg], &Query::or([]), None).unwrap().ids, [1, 2, 3, 4]);
    assert_eq!(select(&[&seg], &Query::and([]), None).unwrap().ids, [1, 2, 3, 4]);
    assert_eq!(
        select(&[&seg], &Query::min_of(0, [Query::literal(b"zzzz")]), None).unwrap().ids,
        [1, 2, 3, 4]
    );
    assert_eq!(select(&[&seg], &Query::min_of(1, []), None).unwrap().ids, [1, 2, 3, 4]);

    // Missing CAP_SIZE widens filesize to all files.
    let (_d2, p2) = build_segment(&files, CAP_ALL & !CAP_SIZE);
    let no_size = Segment::open(&p2).unwrap();
    assert_eq!(
        select(&[&no_size], &Query::filesize(SizeOp::Lt, 1), None).unwrap().ids,
        [1, 2, 3, 4]
    );
}

#[test]
fn multi_segment_sorted_deduped_and_json_roundtrip() {
    let (_d1, p1) = build_segment(&[(50, b"alpha1".to_vec()), (10, b"beta1".to_vec())], CAP_ALL);
    let (_d2, p2) = build_segment(&[(30, b"alpha2".to_vec()), (10, b"alpha1".to_vec())], CAP_ALL);
    let s1 = Segment::open(&p1).unwrap();
    let s2 = Segment::open(&p2).unwrap();

    let query = Query::or([
        Query::and([Query::literal(b"alpha"), Query::filesize(SizeOp::Ge, 6)]),
        Query::min_of(2, [Query::literal(b"beta"), Query::literal(b"1")]),
    ]);
    let json = query.to_json().unwrap();
    let parsed = Query::from_json(&json).unwrap();
    assert_eq!(parsed, query);

    let res = select(&[&s1, &s2], &parsed, None).unwrap();
    assert!(res.complete);
    assert_eq!(res.ids, [10, 30, 50]);

    assert!(matches!(
        Query::from_json("{\"op\":\"literal\",\"bytes\":\"abc\"}"),
        Err(Error::Query(_))
    ));
    assert!(matches!(
        Query::from_json("{\"op\":\"literal\",\"bytes\":\"zz\"}"),
        Err(Error::Query(_))
    ));
}

fn gen_query(rng: &mut Rng, depth: usize, tokens: &[&[u8]]) -> Query {
    if depth == 0 || rng.next().is_multiple_of(3) {
        return match rng.next() % 6 {
            0 => Query::All,
            1 => {
                let bytes = tokens[rng.next() as usize % tokens.len()];
                Query::literal(bytes)
            }
            2 => {
                let bytes = tokens[rng.next() as usize % tokens.len()];
                Query::wide(bytes)
            }
            3 => {
                let len = (rng.next() % 7) as usize;
                Query::literal(rng.bytes(len, b"ab\x00\xff"))
            }
            4 => {
                let len = (rng.next() % 7) as usize;
                Query::wide(rng.bytes(len, b"ab \x1f\xb5"))
            }
            _ => {
                let cmp = match rng.next() % 5 {
                    0 => SizeOp::Lt,
                    1 => SizeOp::Le,
                    2 => SizeOp::Gt,
                    3 => SizeOp::Ge,
                    _ => SizeOp::Eq,
                };
                Query::filesize(cmp, rng.next() % 400)
            }
        };
    }
    let count = (rng.next() % 4) as usize;
    let args: Vec<Query> = (0..count).map(|_| gen_query(rng, depth - 1, tokens)).collect();
    match rng.next() % 3 {
        0 => Query::and(args),
        1 => Query::or(args),
        _ => {
            let min = (rng.next() as usize) % (count + 2);
            Query::min_of(min, args)
        }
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
        b"wide",
        b"text",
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

    let res = select(&[&seg], &Query::literal(b"abcdef"), Some(Instant::now())).unwrap();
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
    bad_cap[12] |= 0x10;
    reseal(&mut bad_cap);
    assert!(matches!(open_bytes(&bad_cap), Err(Error::UnknownCapabilities(0x10))));

    // Optional capability bit in high 16 bits is accepted.
    let mut opt_cap = good;
    opt_cap[14] |= 1;
    reseal(&mut opt_cap);
    let seg = open_bytes(&opt_cap).unwrap();
    let res = select(&[&seg], &Query::literal(b"abcdef"), None).unwrap();
    assert!(res.complete);
    assert_eq!(res.ids, [1]);
}
