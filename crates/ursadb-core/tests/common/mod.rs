//! Files made to be hard to index, and what queries must find in them.

#![allow(dead_code)]

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use ursadb_core::{
    build, select, BuildOptions, Form, Input, Query, Section, Segment, SECTION_NAMES,
};

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, end: usize) -> usize {
        (self.next() >> 33) as usize % end
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| (self.next() >> 56) as u8).collect()
    }

    pub fn text(&mut self, len: usize, alphabet: &[u8]) -> Vec<u8> {
        (0..len).map(|_| alphabet[self.below(alphabet.len())]).collect()
    }
}

pub fn wide(text: &[u8]) -> Vec<u8> {
    text.iter().flat_map(|&byte| [byte, 0]).collect()
}

/// Small files: every length around the sizes the scan works in, runs,
/// repeats, wide text at even and odd places, and bytes whose rows are the
/// first and the last ones there are.
pub fn small_files(rng: &mut Rng) -> Vec<Vec<u8>> {
    let mut files: Vec<_> = (0..9).map(|len| b"abcabcab"[..len].to_vec()).collect();
    for len in (60..72).chain(124..134).chain([4096, 4099, 8195]) {
        files.push(vec![0; len]);
        files.push(rng.text(len, b"ab"));
        // A run up to the end, behind something else.
        for byte in [b'x', 0] {
            let mut file = rng.bytes(len);
            file[len / 2..].fill(byte);
            files.push(file);
        }
    }
    for _ in 0..12 {
        let len = rng.below(6000);
        files.push(rng.bytes(len));
        let mut file = rng.text(len, b"\0\x01abc \xff");
        file.extend(wide(b"some wide text ~"));
        file.extend(b"x\0");
        file.extend(wide(&rng.text(40, b"wide TEXT\x1f\x7f")));
        files.push(file);
    }
    // The inverse of the multiplier: its product is 1.
    let one = (0..5).fold(1u32, |inverse, _| {
        inverse.wrapping_mul(2u32.wrapping_sub(inverse.wrapping_mul(0x9e37_79b9)))
    });
    for row in (0..40u32).chain(0xff_ffd8..=0xff_ffff) {
        let bytes = one.wrapping_mul(row >> 8 | row << 16).to_le_bytes();
        files.push([b"1", &bytes[..3], b"2"].concat());
    }
    files
}

/// Files longer than what is read at once, packed and not, with strings
/// across the places where reads and tiles meet.
pub fn large_files(rng: &mut Rng) -> Vec<Vec<u8>> {
    const MIB: usize = 1 << 20;
    let mut files = vec![
        rng.bytes(MIB + 7),
        rng.bytes(9 * MIB + 300),
        rng.bytes(8 * MIB + 2),
        rng.text(5 * MIB, b"abcdefgh"),
        rng.bytes(2 * MIB),
        rng.bytes(3 * MIB),
    ];
    // Random at first and text later, and the other way round.
    let text = rng.text(3 * MIB, b"many words ");
    files[4].extend(&text);
    files[5].splice(0..0, text);
    for file in &mut files {
        for at in (2 * MIB..file.len()).step_by(2 * MIB) {
            let mark = [b"<mark".as_slice(), &wide(b" wide text "), b"mark>"].concat();
            let start = at - rng.below(mark.len());
            if start + mark.len() <= file.len() {
                file[start..start + mark.len()].copy_from_slice(&mark);
            }
        }
    }
    files
}

/// Files that give a large segment sorted rows: one in which nearly all of them
/// have every value, and one in which each value is in few. Both rows have low
/// numbers. There are no zeros, so that what is found is exact.
pub fn files_of_long_rows(rng: &mut Rng) -> Vec<Vec<u8>> {
    let mut files = vec![Vec::new(); 256];
    for file in &mut files {
        for byte in 1..=255 {
            if rng.below(10) > 0 {
                file.extend([b'j', b'j', b'r', byte]);
            }
        }
        for _ in 0..40 {
            file.extend([1 + rng.below(255) as u8, b'F', 1, b'y']);
        }
    }
    files
}

/// Files on disk and as a build takes them; their catalog ids go up from 100.
pub struct Corpus {
    pub dir: tempfile::TempDir,
    pub files: Vec<Vec<u8>>,
    pub inputs: Vec<Input>,
}

impl Corpus {
    pub fn new(files: Vec<Vec<u8>>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let write = |(nth, data): (usize, &Vec<u8>)| {
            let path = dir.path().join(format!("file{nth}"));
            std::fs::write(&path, data).unwrap();
            (100 + nth as u64, path, Form::Raw)
        };
        let inputs = files.iter().enumerate().map(write).collect();
        Self { dir, files, inputs }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    pub fn build(&self, name: &str, options: &BuildOptions) -> Segment {
        build_part(self.dir.path(), name, &self.inputs, options)
    }

    /// The files that have what the query asks for.
    pub fn direct(&self, query: &Query) -> Vec<u64> {
        let files = (100..).zip(&self.files);
        files.filter(|(_, data)| matches(query, data)).map(|(id, _)| id).collect()
    }
}

pub fn build_part(dir: &Path, name: &str, inputs: &[Input], options: &BuildOptions) -> Segment {
    let path = dir.join(name);
    build(&path, dir, inputs, options).unwrap();
    let segment = Segment::open(&path).unwrap();
    segment.verify().unwrap();
    segment
}

pub fn ids(segments: &[&Segment], query: &Query) -> Vec<u64> {
    let result = select(segments, query, None).unwrap();
    assert!(result.complete);
    result.ids
}

pub fn lit(bytes: &[u8]) -> Query {
    Query::Lit(bytes.to_vec())
}

pub fn contains(data: &[u8], literal: &[u8]) -> bool {
    // SAFETY: the lengths are those of the slices.
    let found = unsafe {
        libc::memmem(data.as_ptr().cast(), data.len(), literal.as_ptr().cast(), literal.len())
    };
    !found.is_null()
}

/// Whether a file has what the query asks for.
pub fn matches(query: &Query, data: &[u8]) -> bool {
    match query {
        Query::All => true,
        Query::Lit(literal) => contains(data, literal),
        Query::Size(ranges) => ranges.iter().any(|&(a, b)| (a..=b).contains(&(data.len() as u64))),
        Query::And(args) => args.iter().all(|arg| matches(arg, data)),
        Query::Or(args) => args.iter().any(|arg| matches(arg, data)),
        Query::Min(min, args) => args.iter().filter(|arg| matches(arg, data)).count() >= *min,
        Query::Near(node, span) => {
            let span = *span as usize;
            (0..data.len().max(1)).any(|at| matches(node, &data[at..data.len().min(at + span)]))
        }
    }
}

/// A literal from a file, likely one across a place where something ends.
pub fn some_literal(rng: &mut Rng, files: &[Vec<u8>]) -> Vec<u8> {
    let file = loop {
        let file = &files[rng.below(files.len())];
        if file.len() >= 3 {
            break file;
        }
    };
    let len = [3, 4, 5, 8, 17, 60, 300, 700][rng.below(8)].min(file.len());
    let len = 3 + rng.below(len - 2);
    let end = file.len() - len;
    let edge = (1 << 20) * (1 + rng.below(1 + (file.len() >> 20)));
    let start = match rng.below(4) {
        0 => end,
        1 => 0,
        2 => (edge + rng.below(8)).saturating_sub(rng.below(len + 8)).min(end),
        _ => rng.below(end + 1),
    };
    let mut literal = file[start..start + len].to_vec();
    // One in four is changed, and so likely in no file.
    if rng.below(4) == 0 {
        literal[rng.below(len)] ^= 1 << rng.below(8);
    }
    literal
}

pub fn some_query(rng: &mut Rng, files: &[Vec<u8>], depth: usize) -> Query {
    if depth == 0 || rng.below(3) == 0 {
        return match rng.below(12) {
            0 => Query::All,
            1 => Query::Size(vec![(rng.below(300) as u64, 300 + rng.below(9000) as u64)]),
            2 => lit(b"ab"),
            _ => lit(&some_literal(rng, files)),
        };
    }
    let count = 1 + rng.below(4);
    let args: Vec<_> = (0..count).map(|_| some_query(rng, files, depth - 1)).collect();
    match rng.below(3) {
        0 => Query::And(args),
        1 => Query::Or(args),
        _ => Query::Min(1 + rng.below(count), args),
    }
}

fn u64_at(bytes: &[u8], at: usize) -> usize {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize
}

/// Where a section lies, from the header.
pub fn section(bytes: &[u8], section: Section) -> std::ops::Range<usize> {
    let entry = 32 + 24 * section as usize;
    let start = u64_at(bytes, entry + 8);
    start..start.saturating_add(u64_at(bytes, entry + 16))
}

/// Makes all checksums and the digest right again, if the header still says
/// where they are.
pub fn reseal(bytes: &mut [u8]) {
    let (pages, sums) = (section(bytes, Section::PageSums), section(bytes, Section::SumSums));
    let whole = sums.end == bytes.len() && pages.end <= sums.start;
    let aligned = pages.start % 4096 == 0 && sums.start % 4096 == 0;
    if !whole || !aligned || pages.len() != pages.start / 1024 {
        return;
    }
    // The header's own checksum stays 0.
    for (from, to) in [(4096..pages.start, pages.start + 4), (pages, sums.start)] {
        for (nth, page) in from.step_by(4096).enumerate() {
            let crc = crc32c::crc32c(&bytes[page..page + 4096]);
            bytes[to + 4 * nth..][..4].copy_from_slice(&crc.to_le_bytes());
        }
    }
    let digest = 32 + 24 * SECTION_NAMES.len() + 40 + 32;
    bytes[digest..digest + 32].fill(0);
    let sealed = Sha256::new().chain_update(&bytes[..4096]).chain_update(&bytes[sums]).finalize();
    bytes[digest..digest + 32].copy_from_slice(&sealed);
}
