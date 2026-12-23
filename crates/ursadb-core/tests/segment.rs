use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use ursadb_core::{
    grams, Builder, Chunking, Error, FileEntry, Kind, Segment, SegmentWriter, CAP_ALL, CAP_G4,
    CAP_PACKED, CAP_SIZE, PARTITION_BITS, SECTION_NAMES,
};

/// The gram sets of one file, straight from the definitions: sorted, distinct.
fn model(data: &[u8]) -> [Vec<u32>; 3] {
    let g4 = data.windows(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect();
    let w4 = data
        .windows(8)
        .filter(|w| (0..4).all(|i| w[2 * i + 1] == 0 && (0x20..=0x7e).contains(&w[2 * i])))
        .map(|w| u32::from_be_bytes([w[0], w[2], w[4], w[6]]))
        .collect();
    let g3 = data.windows(3).map(|w| u32::from_be_bytes([0, w[0], w[1], w[2]])).collect();
    let sorted = |mut grams: Vec<u32>| {
        grams.sort_unstable();
        grams.dedup();
        grams
    };
    let [mut g4, mut w4, g3] = [g4, w4, g3].map(sorted);
    // A packed file: its id is under w4 key 0, and in one g4 list in eight.
    let head = &data[..data.len().min(4 << 20)];
    let distinct = head.windows(4).collect::<HashSet<_>>().len();
    if head.len() >= 1 << 20 && distinct >= head.len() / 2 {
        g4.retain(|gram| gram.wrapping_mul(0x9e37_79b9) < 1 << 29);
        w4.insert(0, 0);
    }
    [g4, w4, g3]
}

fn build(files: &[Vec<u8>], caps: u32) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut builder = Builder::new(caps, None);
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
    // A second pin on the format's bytes: unlike the small checked-in
    // segment, this one has bitmap blocks and many Elias-Fano lists.
    let digest = Sha256::digest(std::fs::read(&path).unwrap());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(hex, "bbf9c82978de294942a1950491134a982b51063de81c4e2750b1b00e0548cadb");
}

#[test]
fn packed_postings_equal_direct_enumeration() {
    let any: Vec<u8> = (0..=255).collect();
    let packed = Rng(0x9e37_79b9_7f4a_7c15).bytes(1 << 20, &any);
    let files = vec![b"not packed".to_vec(), packed];
    let (_dir, path) = build(&files, CAP_ALL);
    assert_matches(&Segment::open(&path).unwrap(), &files);
}

/// How many pages of the file are in memory.
#[cfg(target_os = "linux")]
fn cached_pages(path: &Path) -> usize {
    let map = unsafe { memmap2::Mmap::map(&std::fs::File::open(path).unwrap()).unwrap() };
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut cached = vec![0u8; map.len().div_ceil(page)];
    let addr = map.as_ptr().cast_mut().cast();
    assert_eq!(unsafe { libc::mincore(addr, map.len(), cached.as_mut_ptr()) }, 0);
    cached.iter().filter(|&&page| page & 1 != 0).count()
}

#[test]
#[cfg(target_os = "linux")]
fn a_lookup_reads_only_the_pages_it_walks() {
    use std::os::fd::AsRawFd;
    // One-file lists all over the key space: megabytes of directory and lists.
    let data = Rng(7).bytes(400_000, &(0..=255).collect::<Vec<u8>>());
    let (_dir, path) = build(std::slice::from_ref(&data), CAP_G4);
    let file = std::fs::File::open(&path).unwrap();
    file.sync_all().unwrap();
    unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    if cached_pages(&path) != 0 {
        return; // a filesystem that keeps its files in memory
    }
    let segment = Segment::open(&path).unwrap();
    let opened = cached_pages(&path);
    let gram = u32::from_be_bytes(data[200_000..200_004].try_into().unwrap());
    assert_eq!(segment.postings(Kind::G4, gram).unwrap().unwrap().to_vec().unwrap(), [0]);
    // A mid node, a block and a list. Read-ahead would add dozens around each.
    let read = cached_pages(&path) - opened;
    assert!(read <= 8, "one lookup read {read} pages");
}

#[test]
fn partitions_follow_each_kinds_key_width() {
    assert_eq!(Kind::G4.partition(0xabcd_ef01), 0xabc);
    assert_eq!(Kind::W4.partition(0x7e7e_7e7e), 0x7e7);
    assert_eq!(Kind::G3.partition(0x00ab_cdef), 0xabc);
    assert_eq!(Kind::G3.partition(0x00ff_ffff), (1 << PARTITION_BITS) - 1);
}

/// Set `URSADB_CORPUS` to a directory of real files to run this; it reads them, nothing more.
#[test]
#[ignore = "needs URSADB_CORPUS"]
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
    walk(Path::new(&std::env::var("URSADB_CORPUS").expect("URSADB_CORPUS")), &mut paths);
    paths.sort();
    let wanted = std::env::var("URSADB_CORPUS_FILES").map_or(300, |n| n.parse().unwrap());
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

fn u64_at(bytes: &[u8], at: usize) -> usize {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

/// Length of the header: 32 fixed bytes, 24 per section, reserved word, checksum.
fn header_len(bytes: &[u8]) -> usize {
    32 + 24 * u16::from_le_bytes([bytes[10], bytes[11]]) as usize + 8
}

/// Recomputes every checksum, so that damage reaches the decoder.
fn reseal(bytes: &mut [u8]) {
    let header_len = header_len(bytes);
    for entry in (32..header_len - 8).step_by(24) {
        let (offset, len) = (u64_at(bytes, entry + 8), u64_at(bytes, entry + 16));
        if let Some(section) = offset.checked_add(len).and_then(|end| bytes.get(offset..end)) {
            let crc = crc32c::crc32c(section);
            bytes[entry + 4..entry + 8].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let crc = crc32c::crc32c(&bytes[..header_len - 4]);
    bytes[header_len - 4..header_len].copy_from_slice(&crc.to_le_bytes());
}

/// Every lookup must return what the cursor walk returns.
fn assert_lookups_match_cursor(segment: &Segment) {
    for kind in Kind::ALL {
        let mut cursor = segment.cursor(kind).unwrap();
        while let Some((gram, list)) = cursor.next().unwrap() {
            let found = segment.postings(kind, gram).unwrap().map(|list| list.to_vec().unwrap());
            assert_eq!(found, Some(list.to_vec().unwrap()), "{kind:?} {gram:08x}");
        }
    }
}

/// A segment with four files and the given g4 lists, as bytes.
fn written(lists: &[(u32, &[u32])]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut writer = SegmentWriter::create(&path, CAP_ALL, None, 4).unwrap();
    for &(gram, ids) in lists {
        writer.push(Kind::G4, gram, ids).unwrap();
    }
    writer.finish((0..4).map(|i| FileEntry { catalog_id: i, size: i, sha256: [0; 32] })).unwrap();
    std::fs::read(&path).unwrap()
}

/// The g4 directory section of a segment.
fn g4_directory(bytes: &[u8]) -> usize {
    open(bytes).unwrap().sections()[1].unwrap().offset
}

// The next two segments have valid checksums and a cursor walk that decodes
// cleanly, but a directory that sends lookups elsewhere.

/// A segment with every optional part names each of its sections.
#[test]
fn every_section_has_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let chunking = Chunking::new(256, 256, 256, 64).unwrap();
    let mut builder =
        Builder::chunked(CAP_ALL, Some("0..2048".parse().unwrap()), chunking).unwrap();
    for (i, data) in small().iter().enumerate() {
        builder.add(i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    let segment = Segment::open(&path).unwrap();
    let ids: Vec<u32> = segment.section_table().iter().map(|section| section.id).collect();
    assert_eq!(ids, (0..SECTION_NAMES.len() as u32).collect::<Vec<_>>());
}

#[test]
fn verify_refuses_a_block_whose_grams_are_out_of_order() {
    let mut bytes = written(&[(0x7700_0001, &[0, 1]), (0x7700_0002, &[2, 3])]);
    let grams = g4_directory(&bytes) + 14; // one block: 14-byte header, then the grams
    assert_eq!(bytes[grams..grams + 3], [0x01, 0x10, 0x00]); // low parts of [1, 2]
    bytes[grams..grams + 3].copy_from_slice(&[0x02, 0x08, 0x00]); // now [2, 1]
    reseal(&mut bytes);
    assert!(matches!(open(&bytes).unwrap().verify(), Err(Error::Corrupt(_))));
}

#[test]
fn verify_refuses_a_block_that_points_at_another_list() {
    let mut bytes = written(&[(0x1000_0000, &[0, 1]), (0x2000_0000, &[2, 3])]);
    let block = g4_directory(&bytes) + 18 + 136; // after the first block and its mid node
    assert_eq!(bytes[block..block + 8], 3u64.to_le_bytes()); // posting base of the second list
    bytes[block] = 0;
    reseal(&mut bytes);
    assert!(matches!(open(&bytes).unwrap().verify(), Err(Error::Corrupt(_))));
}

#[test]
fn verify_refuses_packed_files_without_their_capability() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("segment");
    let mut writer = SegmentWriter::create(&path, CAP_ALL, None, 1).unwrap();
    writer.push(Kind::W4, grams::PACKED, &[0]).unwrap();
    writer.finish([FileEntry { catalog_id: 7, size: 1, sha256: [0; 32] }]).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    open(&bytes).unwrap().verify().unwrap();
    bytes[12] &= !(CAP_PACKED as u8);
    reseal(&mut bytes);
    assert!(matches!(open(&bytes).unwrap().verify(), Err(Error::Corrupt(_))));
}

/// Random damage with all checksums recomputed: whatever still verifies must
/// answer lookups exactly as the cursor walk does, and nothing may panic.
#[test]
fn verified_mutants_answer_lookups_like_the_cursor() {
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    // Small, so that hundreds of full walks stay quick, but with all three
    // kinds, both list codings and several blocks per directory.
    let mut files: Vec<_> = (0..12).map(|i| rng.bytes(40 + 8 * i, b"abcdef")).collect();
    files.push(rng.bytes(64, b"ab").iter().flat_map(|&c| [c, 0]).collect());
    let (_dir, path) = build(&files, CAP_ALL);
    let good = std::fs::read(&path).unwrap();
    let sections = *open(&good).unwrap().sections();
    let mut verified = 0;
    for round in 0..600 {
        let mut bytes = good.clone();
        for _ in 0..1 + rng.next() % 4 {
            // Mostly postings and directories, now and then the section table.
            let (start, len) = match sections[rng.next() as usize % 6] {
                _ if round % 16 == 0 => (32, header_len(&good) - 40),
                Some(section) => (section.offset, section.len),
                None => unreachable!(),
            };
            bytes[start + rng.next() as usize % len] ^= 1 << (rng.next() % 8);
        }
        reseal(&mut bytes);
        let Ok(segment) = open(&bytes) else { continue };
        for kind in Kind::ALL {
            // Unverified segments may be wrong, but must fail cleanly.
            let Ok(mut cursor) = segment.cursor(kind) else { continue };
            while let Ok(Some((gram, list))) = cursor.next() {
                let _ =
                    (list.to_vec(), segment.postings(kind, gram).map(|l| l.map(|l| l.to_vec())));
            }
        }
        if segment.verify().is_ok() {
            assert_lookups_match_cursor(&segment);
            verified += 1;
        }
    }
    // Only damage that turns one valid segment into another survives, e.g. a changed file id.
    println!("{verified} of 600 mutants verified");
}

/// Inserts `extra` at `at`, growing the section `grow` if there is one, and
/// moves the sections behind it.
fn insert(bytes: &mut Vec<u8>, at: usize, extra: &[u8], grow: Option<u32>) {
    let add = |bytes: &mut Vec<u8>, at: usize| {
        let sum = (u64_at(bytes, at) + extra.len()) as u64;
        bytes[at..at + 8].copy_from_slice(&sum.to_le_bytes());
    };
    for entry in (32..header_len(bytes) - 8).step_by(24) {
        if Some(u32::from_le_bytes(bytes[entry..entry + 4].try_into().unwrap())) == grow {
            add(bytes, entry + 16);
        } else if u64_at(bytes, entry + 8) >= at {
            add(bytes, entry + 8);
        }
    }
    add(bytes, 24);
    bytes.splice(at..at, extra.iter().copied());
    reseal(bytes);
}

// verify accepts a segment only if it is byte for byte what a writer makes.
// Each of the next three has valid checksums and reads back the same lists.

#[test]
fn verify_refuses_a_list_in_the_other_coding() {
    let mut bytes = written(&[(7, &[1, 3])]);
    let postings = open(&bytes).unwrap().sections()[0].unwrap();
    assert_eq!(bytes[postings.offset..][..3], [4, 1, 2], "two ids as varints");
    // The same list in Elias-Fano is as long; a writer picks varints on a tie.
    bytes[postings.offset..][..3].copy_from_slice(&[5, 0b11, 0b101]);
    reseal(&mut bytes);
    let segment = open(&bytes).unwrap();
    assert_eq!(segment.postings(Kind::G4, 7).unwrap().unwrap().to_vec().unwrap(), [1, 3]);
    assert!(matches!(
        segment.verify(),
        Err(Error::Corrupt("posting list is not what a writer produces"))
    ));
}

#[test]
fn verify_refuses_bytes_after_a_directory() {
    let mut bytes = written(&[(7, &[1, 3])]);
    let directory = open(&bytes).unwrap().sections()[1].unwrap();
    // A second copy of the root pointer: lookups still find the root.
    let end = directory.offset + directory.len;
    let pointer = bytes[end - 8..end].to_vec();
    insert(&mut bytes, end, &pointer, Some(1));
    let segment = open(&bytes).unwrap();
    assert_eq!(segment.sections()[1].unwrap().len, directory.len + 8);
    assert_lookups_match_cursor(&segment);
    assert!(matches!(
        segment.verify(),
        Err(Error::Corrupt("directory is not what a writer produces"))
    ));
}

#[test]
fn open_refuses_a_gap_before_the_trailer() {
    let mut bytes = written(&[(7, &[1, 3])]);
    let trailer = bytes.len() - 8;
    insert(&mut bytes, trailer, &[0; 8], None);
    assert!(matches!(open(&bytes), Err(Error::Corrupt("sections do not tile the file"))));
}

/// v1 readers accept sections and optional capability bits they do not know.
#[test]
fn unknown_sections_and_optional_capabilities_are_ignored() {
    let (_dir, path) = build(&small(), CAP_ALL);
    let good = std::fs::read(&path).unwrap();
    let (old_header, body_end) = (header_len(&good), good.len() - 8);
    let payload = b"extra";

    let mut bytes = good[..old_header - 8].to_vec();
    let count = u16::from_le_bytes([good[10], good[11]]) + 1;
    bytes[10..12].copy_from_slice(&count.to_le_bytes());
    bytes[14] |= 1; // capability bit 16, the first optional one
    bytes[24..32].copy_from_slice(&((good.len() + 24 + payload.len()) as u64).to_le_bytes());
    for entry in (32..old_header - 8).step_by(24) {
        let offset = u64_at(&good, entry + 8) as u64 + 24;
        bytes[entry + 8..entry + 16].copy_from_slice(&offset.to_le_bytes());
    }
    bytes.extend(100u32.to_le_bytes()); // a section id no reader knows
    bytes.extend([0; 4]);
    bytes.extend(((body_end + 24) as u64).to_le_bytes());
    bytes.extend((payload.len() as u64).to_le_bytes());
    bytes.extend([0; 8]); // reserved word and checksum
    bytes.extend(&good[old_header..body_end]);
    bytes.extend(payload);
    bytes.extend(&good[body_end..]);
    reseal(&mut bytes);

    let segment = open(&bytes).unwrap();
    assert_eq!(segment.capabilities(), CAP_ALL | 1 << 16);
    assert_matches(&segment, &small());

    let end = bytes.len() - 9;
    bytes[end] ^= 1; // the unknown section is still covered by its checksum
    assert!(matches!(open(&bytes).unwrap().verify(), Err(Error::Checksum("unknown section"))));
}

#[test]
fn damaged_segments_are_refused() {
    let (_dir, path) = build(&small(), CAP_ALL);
    let good = std::fs::read(&path).unwrap();
    open(&good).unwrap().verify().unwrap();

    for len in [0, 7, 8, 31, 32, 231, 232, good.len() / 2, good.len() - 1] {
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
    bytes[13] |= 1; // the first bit without a meaning
    reseal(&mut bytes);
    assert!(matches!(open(&bytes), Err(Error::UnknownCapabilities(0x100))));

    // Any header byte, including the reserved word and the checksum itself.
    let header_len = header_len(&good);
    assert_eq!(header_len, 32 + 24 * 8 + 8);
    for at in [10, 12, 14, 16, 24, 32, 100, header_len - 8, header_len - 4, header_len - 1] {
        let mut bytes = good.clone();
        bytes[at] ^= 0x40;
        assert!(open(&bytes).is_err(), "header byte {at}");
    }

    // A well-sealed header is still refused if its reserved word is set, or
    // if its sections overlap, leave a gap or do not match the capabilities.
    for (at, what) in
        [(header_len - 8, "reserved"), (32 + 8, "offset"), (32 + 16, "length"), (12, "capability")]
    {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        reseal(&mut bytes);
        assert!(matches!(open(&bytes), Err(Error::Corrupt(_))), "{what}");
    }

    // One flipped bit in each section passes the cheap open and fails verify.
    let sections = *open(&good).unwrap().sections();
    for (name, section) in SECTION_NAMES.iter().zip(sections) {
        let section = section.expect(name);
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
    let entries = || std::fs::read_dir(dir.path()).unwrap().count();
    assert!(matches!(
        SegmentWriter::create(&path, 0x100, None, 2),
        Err(Error::UnknownCapabilities(0x100))
    ));

    // A file table of the wrong length is refused, and a writer that does
    // not finish leaves nothing behind.
    let writer = SegmentWriter::create(&path, CAP_ALL, None, 2).unwrap();
    assert!(matches!(writer.finish(files[..1].to_vec()), Err(Error::Invalid(_))));
    drop(SegmentWriter::create(&path, CAP_ALL, None, 2).unwrap());
    assert_eq!(entries(), 0);

    let mut writer = SegmentWriter::create(&path, CAP_ALL & !CAP_SIZE, None, 2).unwrap();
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
    // A second writer for the same path does not disturb the first.
    drop(SegmentWriter::create(&path, CAP_ALL, None, 2).unwrap());
    writer.finish(files).unwrap();
    assert_eq!(entries(), 1, "only the segment remains");

    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    assert_eq!(segment.postings(Kind::G4, 5).unwrap().unwrap().to_vec().unwrap(), [0, 1]);
    assert!(segment.cursor(Kind::W4).unwrap().next().unwrap().is_none());
    assert_eq!(segment.postings(Kind::G3, 9).unwrap().unwrap().to_vec().unwrap(), [1]);
    assert!(SegmentWriter::create(&path, CAP_ALL, None, 2).is_err(), "segments are never replaced");
}

/// The checked-in segment pins format v1 byte for byte. If this fails, the
/// format changed: that needs a new major version, not a new fixture.
#[test]
fn golden_segment_is_reproduced_byte_for_byte() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1.seg");
    let (_dir, path) = build(&small(), CAP_ALL);
    if std::env::var_os("URSADB_WRITE_FIXTURE").is_some() {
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

#[test]
fn a_directory_offset_near_the_top_of_the_address_space_does_not_panic() {
    // Found by the segment fuzzer: read-ahead added its window to a child
    // offset straight from the directory and overflowed.
    let mut bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fuzz/seeds/segment/overflow-prefetch"
    ))
    .unwrap();
    reseal(&mut bytes);
    let segment = open(&bytes).unwrap();
    for kind in Kind::ALL {
        let Ok(mut cursor) = segment.cursor(kind) else { continue };
        while let Ok(Some(_)) = cursor.next() {}
    }
}

#[test]
fn a_fast_copy_serves_everything_but_the_posting_lists() {
    let files = corpus();
    let (dir, path) = build(&files, CAP_ALL);
    let fast = tempfile::tempdir().unwrap();
    assert!(!Segment::open_with_fast_copy(&path, fast.path()).unwrap().has_fast_copy());
    Segment::write_fast_copy(&path, fast.path()).unwrap();
    let segment = Segment::open_with_fast_copy(&path, fast.path()).unwrap();
    assert!(segment.has_fast_copy());
    assert_matches(&segment, &files);
    // Copies made at the same time each write a file of their own.
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| Segment::write_fast_copy(&path, fast.path()).unwrap());
        }
    });
    let names: Vec<_> =
        std::fs::read_dir(fast.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names, ["segment.fast"]);
    assert_matches(&Segment::open_with_fast_copy(&path, fast.path()).unwrap(), &files);
    // A copy that cannot be read is ignored, like one that is too short or too long.
    assert!(!Segment::open_with_fast_copy(&path, &path).unwrap().has_fast_copy());
    let copy_path = fast.path().join("segment.fast");
    let copy = std::fs::read(&copy_path).unwrap();
    for len in [copy.len() - 1, copy.len() + 1] {
        let mut wrong = copy.clone();
        wrong.resize(len, 0);
        std::fs::write(&copy_path, &wrong).unwrap();
        assert!(!Segment::open_with_fast_copy(&path, fast.path()).unwrap().has_fast_copy());
    }
    // Damage in the copy itself is found by the checksum pass.
    let mut damaged = copy.clone();
    let header = 32 + 24 * segment.section_table().len() + 8;
    damaged[header] ^= 1;
    std::fs::write(&copy_path, &damaged).unwrap();
    let broken = Segment::open_with_fast_copy(&path, fast.path()).unwrap();
    assert!(broken.has_fast_copy());
    assert!(matches!(broken.verify_checksums(), Err(Error::Checksum("g4 directory"))));
    std::fs::write(&copy_path, &copy).unwrap();

    // Damage every section of the segment that the copy holds: lookups
    // still answer, and only the full checksum pass sees it.
    let mut lists = Vec::new();
    for kind in Kind::ALL {
        let mut cursor = segment.cursor(kind).unwrap();
        while let Some((gram, list)) = cursor.next().unwrap() {
            lists.push((kind, gram, list.to_vec().unwrap()));
        }
    }
    let mut bytes = std::fs::read(&path).unwrap();
    for section in segment.section_table().iter().filter(|s| !matches!(s.id, 0 | 2 | 4)) {
        bytes[section.offset..][..section.len].fill(0xff);
    }
    std::fs::write(&path, &bytes).unwrap();
    let segment = Segment::open_with_fast_copy(&path, fast.path()).unwrap();
    for (kind, gram, ids) in lists {
        assert_eq!(segment.postings(kind, gram).unwrap().unwrap().to_vec().unwrap(), ids);
    }
    assert_eq!((segment.file_id(3).unwrap().0, segment.size(3).unwrap()), (1003, 3));
    assert!(matches!(segment.verify_checksums(), Err(Error::Checksum("g4 directory"))));

    // A copy made from another segment of the same name is ignored.
    std::fs::remove_file(&path).unwrap();
    let mut builder = Builder::new(CAP_ALL, None);
    for (i, data) in small().iter().enumerate() {
        builder.add(1000 + i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    let segment = Segment::open_with_fast_copy(&path, fast.path()).unwrap();
    assert!(!segment.has_fast_copy());
    assert_matches(&segment, &small());
    std::fs::write(fast.path().join("segment.fast"), b"").unwrap();
    assert!(!Segment::open_with_fast_copy(&path, fast.path()).unwrap().has_fast_copy());
    drop(dir);

    // Chunked and sliced: the units and slice sections come from the copy too.
    let (dir, path) = (tempfile::tempdir().unwrap(), fast.path().join("chunked"));
    let chunking = Chunking::new(256, 256, 256, 64).unwrap();
    let mut builder =
        Builder::chunked(CAP_ALL, Some("0..2048".parse().unwrap()), chunking).unwrap();
    for (i, data) in corpus().iter().enumerate() {
        builder.add(i as u64, data).unwrap();
    }
    builder.finish(&path).unwrap();
    Segment::write_fast_copy(&path, dir.path()).unwrap();
    let segment = Segment::open_with_fast_copy(&path, dir.path()).unwrap();
    assert!(segment.has_fast_copy());
    segment.verify().unwrap();
}
