use s2core::{
    Builder, Error, FileEntry, Kind, Segment, SegmentWriter, CAP_ALL, CAP_G4, CAP_SIZE,
    SECTION_NAMES,
};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The gram sets of one file, straight from the definitions: sorted, distinct.
fn model(data: &[u8]) -> [Vec<u32>; 3] {
    let g4 = data.windows(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect();
    let w4 = data
        .windows(8)
        .filter(|w| (0..4).all(|i| w[2 * i + 1] == 0 && (0x20..=0x7e).contains(&w[2 * i])))
        .map(|w| u32::from_be_bytes([w[0], w[2], w[4], w[6]]))
        .collect();
    let g3 = data.windows(3).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]])).collect();
    [g4, w4, g3].map(|mut grams: Vec<u32>| {
        grams.sort_unstable();
        grams.dedup();
        grams
    })
}

fn build(files: &[Vec<u8>], caps: u32) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut builder = Builder::new(caps);
    for (i, data) in files.iter().enumerate() {
        builder.add(1000 + i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    (dir, path)
}

/// Asserts that the segment holds exactly the postings, sizes and ids of `files`.
fn assert_matches(segment: &Segment, files: &[Vec<u8>]) {
    segment.verify().unwrap();
    assert_eq!(segment.file_count() as usize, files.len());
    let models: Vec<_> = files.iter().map(|data| model(data)).collect();
    for (id, data) in files.iter().enumerate() {
        assert_eq!(segment.size(id as u32).unwrap(), data.len() as u64);
        let sha256: [u8; 32] = Sha256::digest(data).into();
        assert_eq!(segment.file_id(id as u32).unwrap(), (1000 + id as u64, sha256));
    }
    for kind in Kind::ALL {
        let mut cursor = segment.cursor(kind).unwrap();
        let (mut previous, mut postings, mut wrong) = (None, 0, 0);
        while let Some((gram, list)) = cursor.next().unwrap() {
            assert!(previous < Some(gram), "{kind:?} grams not ascending");
            let ids = list.to_vec().unwrap();
            assert_eq!(ids.len(), list.count());
            let found = segment.postings(kind, gram).unwrap().expect("gram in directory");
            assert_eq!(found.to_vec().unwrap(), ids, "{kind:?} {gram:08x}");
            // The gap up to this gram holds no grams; probe its two ends.
            for absent in [previous.map_or(0, |p| p + 1), gram.wrapping_sub(1)] {
                if absent < gram && previous.is_none_or(|p| p < absent) {
                    assert!(segment.postings(kind, absent).unwrap().is_none());
                }
            }
            for id in ids {
                wrong +=
                    usize::from(models[id as usize][kind as usize].binary_search(&gram).is_err());
            }
            postings += list.count();
            previous = Some(gram);
        }
        let expected: usize = models.iter().map(|m| m[kind as usize].len()).sum();
        // No posting outside the model and as many as the model has: the sets are equal.
        assert_eq!((wrong, postings), (0, expected), "{kind:?} postings differ from enumeration");
    }
}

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

fn corpus() -> Vec<Vec<u8>> {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let any: Vec<u8> = (0..=255).collect();
    // Shorter than a gram, exactly one gram, a little more.
    let mut files: Vec<Vec<u8>> = (0..=9).map(|len| rng.bytes(len, &any)).collect();
    for i in 0..40 {
        // Unrelated binaries: one-file lists scattered over the whole key space.
        files.push(rng.bytes(1024 + 64 * i, &any));
        // A tiny alphabet: the same few grams in every file, so dense lists.
        files.push(rng.bytes(2048, b"abc"));
        // UTF-16LE text at even and odd offsets, with characters w4 must skip.
        let text = rng.bytes(300, b"wide strings \x7f\x1f");
        let mut wide = vec![0xff; i % 2];
        wide.extend(text.iter().flat_map(|&c| [c, 0]));
        wide.extend(rng.bytes(16, &any));
        files.push(wide);
    }
    files.push(rng.bytes(300_000, &any));
    // Blocks of 4096 consecutive grams that are full or mostly full, which
    // the directory stores as bitmaps; the sparse ones above are Elias-Fano.
    for (prefix, skip) in [([0xaa, 0xbb], 4096), ([0xaa, 0xcc], 3)] {
        let dense = (0..4096u16).filter(|v| v % skip != 1);
        files.push(
            dense.flat_map(|v| [prefix[0], prefix[1], 0xc0 | (v >> 8) as u8, v as u8]).collect(),
        );
    }
    files
}

#[test]
fn postings_equal_direct_enumeration() {
    let files = corpus();
    let (_dir, path) = build(&files, CAP_ALL);
    assert_matches(&Segment::open(&path).unwrap(), &files);
}

/// Set `S2_CORPUS` to a directory of real files to run this; it reads them, nothing more.
#[test]
#[ignore = "needs S2_CORPUS"]
fn corpus_postings_equal_direct_enumeration() {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut paths = Vec::new();
    walk(Path::new(&std::env::var("S2_CORPUS").expect("S2_CORPUS")), &mut paths);
    paths.sort();
    let wanted = std::env::var("S2_CORPUS_FILES").map_or(300, |n| n.parse().unwrap());
    let stride = (paths.len() / wanted).max(1);
    let files: Vec<_> =
        paths.iter().step_by(stride).take(wanted).map(|p| std::fs::read(p).unwrap()).collect();
    let (_dir, path) = build(&files, CAP_ALL);
    assert_matches(&Segment::open(&path).unwrap(), &files);
    let bytes: usize = files.iter().map(Vec::len).sum();
    let segment = std::fs::metadata(&path).unwrap().len();
    println!("{} files, {bytes} bytes, segment {segment} bytes", files.len());
}

fn small() -> Vec<Vec<u8>> {
    let wide: Vec<u8> = b"wide text".iter().flat_map(|&c| [c, 0]).collect();
    vec![b"hello stage two".to_vec(), wide, b"abc".to_vec(), Vec::new()]
}

/// Writes `bytes` as a segment file and opens it.
fn open(bytes: &[u8]) -> Result<Segment, Error> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    std::fs::write(&path, bytes).unwrap();
    Segment::open(&path)
}

fn reseal(bytes: &mut [u8]) {
    let crc = crc32c::crc32c(&bytes[..228]);
    bytes[228..232].copy_from_slice(&crc.to_le_bytes());
}

#[test]
fn damaged_segments_are_refused() {
    let (_dir, path) = build(&small(), CAP_ALL);
    let good = std::fs::read(&path).unwrap();
    open(&good).unwrap().verify().unwrap();

    for len in [0, 7, 8, 231, 232, good.len() / 2, good.len() - 1] {
        assert!(open(&good[..len]).is_err(), "truncated to {len} bytes");
    }
    let mut longer = good.clone();
    longer.push(0);
    assert!(matches!(open(&longer), Err(Error::Truncated)));

    let mut bytes = good.clone();
    bytes[0] ^= 1;
    assert!(matches!(open(&bytes), Err(Error::BadMagic)));

    let mut bytes = good.clone();
    let end = bytes.len() - 1;
    bytes[end] ^= 1;
    assert!(matches!(open(&bytes), Err(Error::Truncated)));

    let mut bytes = good.clone();
    bytes[8..10].copy_from_slice(&2u16.to_le_bytes());
    reseal(&mut bytes);
    assert!(matches!(open(&bytes), Err(Error::UnsupportedVersion(2))));

    let mut bytes = good.clone();
    bytes[12] |= 0x10;
    reseal(&mut bytes);
    assert!(matches!(open(&bytes), Err(Error::UnknownCapabilities(0x10))));

    // Any header byte, including the reserved ones and the checksum itself.
    for at in [10, 12, 16, 24, 32, 100, 224, 228, 231] {
        let mut bytes = good.clone();
        bytes[at] ^= 0x40;
        assert!(open(&bytes).is_err(), "header byte {at}");
    }

    // One flipped bit in each section passes the cheap open and fails verify.
    let sections = *open(&good).unwrap().sections();
    for (name, section) in SECTION_NAMES.iter().zip(sections) {
        assert!(section.len > 0, "{name} is empty");
        for at in [section.offset, section.offset + section.len - 1] {
            let mut bytes = good.clone();
            bytes[at] ^= 1;
            let result = open(&bytes).unwrap().verify();
            assert!(matches!(result, Err(Error::Checksum(found)) if found == *name), "{name}");
        }
    }
}

#[test]
fn absent_capabilities_are_reported() {
    let (_dir, path) = build(&small(), CAP_G4);
    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    assert_eq!(segment.capabilities(), CAP_G4);
    assert_eq!(
        segment
            .postings(Kind::G4, u32::from_be_bytes(*b"hell"))
            .unwrap()
            .unwrap()
            .to_vec()
            .unwrap(),
        [0]
    );
    assert!(matches!(segment.postings(Kind::W4, 0), Err(Error::MissingCapability("w4"))));
    assert!(matches!(segment.cursor(Kind::G3), Err(Error::MissingCapability("g3"))));
    assert!(matches!(segment.size(0), Err(Error::MissingCapability("size"))));
    assert_eq!(segment.file_id(2).unwrap().0, 1002);
}

#[test]
fn writer_rejects_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let files = vec![FileEntry { catalog_id: 7, size: 1, sha256: [0; 32] }; 2];
    assert!(matches!(
        SegmentWriter::create(&path, 0x100, &files),
        Err(Error::UnknownCapabilities(0x100))
    ));
    let mut writer = SegmentWriter::create(&path, CAP_ALL & !CAP_SIZE, &files).unwrap();
    writer.push(Kind::G4, 5, &[0, 1]).unwrap();
    for (kind, gram, ids) in [
        (Kind::G4, 5, &[0][..]), // gram repeated
        (Kind::G4, 4, &[0]),     // gram going back
        (Kind::G4, 6, &[]),      // empty list
        (Kind::G4, 6, &[1, 0]),  // ids not ascending
        (Kind::G4, 6, &[2]),     // id outside the file table
        (Kind::G3, 1 << 24, &[0]),
    ] {
        assert!(matches!(writer.push(kind, gram, ids), Err(Error::Invalid(_))), "{gram} {ids:?}");
    }
    writer.push(Kind::G3, 9, &[1]).unwrap();
    assert!(matches!(writer.push(Kind::W4, 9, &[1]), Err(Error::Invalid(_))), "kind going back");
    assert!(!path.exists(), "nothing is published before finish");
    writer.finish().unwrap();

    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    assert_eq!(segment.postings(Kind::G4, 5).unwrap().unwrap().to_vec().unwrap(), [0, 1]);
    assert!(segment.cursor(Kind::W4).unwrap().next().unwrap().is_none());
    assert_eq!(segment.postings(Kind::G3, 9).unwrap().unwrap().to_vec().unwrap(), [1]);
    assert!(SegmentWriter::create(&path, CAP_ALL, &files).is_err(), "segments are never replaced");
}

/// The checked-in segment pins format v1 byte for byte. If this fails, the
/// format changed: that needs a new major version, not a new fixture.
#[test]
fn golden_segment_is_reproduced_byte_for_byte() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1.s2seg");
    let (_dir, path) = build(&small(), CAP_ALL);
    if std::env::var_os("S2_WRITE_FIXTURE").is_some() {
        std::fs::copy(&path, &fixture).unwrap();
    }
    assert!(std::fs::read(&path).unwrap() == std::fs::read(&fixture).unwrap());

    let segment = Segment::open(&fixture).unwrap();
    assert_matches(&segment, &small());
    let ids = |kind, gram: &[u8; 4]| {
        segment
            .postings(kind, u32::from_be_bytes(*gram))
            .unwrap()
            .map(|list| list.to_vec().unwrap())
    };
    assert_eq!(ids(Kind::G4, b"hell"), Some(vec![0]));
    assert_eq!(ids(Kind::G4, b"e\0 \0"), Some(vec![1]));
    assert_eq!(ids(Kind::W4, b"wide"), Some(vec![1]));
    assert_eq!(ids(Kind::W4, b"hell"), None);
    assert_eq!(ids(Kind::G3, b"\0abc"), Some(vec![2]));
    assert_eq!(ids(Kind::G3, b"\0e\0 "), Some(vec![1]));
}
