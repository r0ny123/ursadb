//! Units: what the posting lists of a chunked segment point to.
//!
//! A chunked build cuts every file into content-defined chunks and indexes
//! each distinct chunk once, whichever files it is in. A posting then says
//! that a gram is somewhere in a few kilobytes, not somewhere in a file, so
//! grams that must sit close together can be asked for together.
//!
//! * A **chunk** is a stretch of a file between two cuts. Cuts depend only
//!   on the bytes since the last one (a gear rolling hash, with a stricter
//!   mask before the average length and a laxer one after it), so equal
//!   content in two files is mostly cut alike. Every chunk but a file's last
//!   is at least `min` and at most `max` bytes long; the last is whatever is
//!   left. An empty file has no chunks.
//! * A **seam** is the last `window - 1` bytes of a chunk followed by the
//!   first `window - 1` bytes of the chunk after it in some file, or all of
//!   a chunk that is shorter. Chunks are at least `window - 1` bytes long
//!   unless they end a file, so a stretch of at most `window` bytes crosses
//!   at most one cut, and lies whole in one chunk or in one seam.
//!
//! The window is at least 8 bytes, the longest a gram is, so every gram of a
//! file is a gram of one of its units. The g4 and w4 lists of a chunked
//! segment hold units. Its g3 lists hold files, as in any segment: a 3-byte
//! string says little, and listing the units of each one would cost more
//! than all the rest.
//!
//! Chunks are the same unit when their bytes are equal; a hash only finds
//! the ones to compare. Seams are the same unit when their two chunks are.
//! A build assigns dense ids in order of first use:
//! going through the files in id order, each file's chunks in order, a chunk
//! not seen before takes the next id, and then so does its seam with the
//! chunk before it, if that pair was not seen before. Compaction appends the
//! units of each input segment, keeping its chunks and seams intact.

use crate::{Error, Result};

/// How a chunked build cuts files, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunking {
    /// Shortest chunk that does not end a file.
    pub min: u32,
    /// Where the cut condition relaxes; chunks come out about this long.
    pub avg: u32,
    /// Longest chunk.
    pub max: u32,
    /// The longest stretch of bytes that is sure to lie within one unit.
    pub window: u32,
    /// Bits of the content hash in use; fewer only in tests, to make chunks collide.
    pub(crate) hash_mask: u64,
}

impl Default for Chunking {
    fn default() -> Self {
        Self { min: 1 << 10, avg: 4 << 10, max: 32 << 10, window: 256, hash_mask: u64::MAX }
    }
}

const fn mix(mut x: u64) -> u64 {
    x ^= x >> 33;
    x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
    x ^= x >> 33;
    x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    x ^ x >> 33
}

/// The rolling hash's value for each byte.
const GEAR: [u64; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        table[byte] = mix(byte as u64 * 0x123_4567 + 7);
        byte += 1;
    }
    table
};

impl Chunking {
    /// Chunks of about `avg` bytes, from a quarter to eight times that.
    pub fn with_average(avg: u32) -> Result<Self> {
        let max = avg.checked_mul(8).ok_or(Error::Invalid("chunks too long"))?;
        Self::new(avg / 4, avg, max, Self::default().window)
    }

    pub fn new(min: u32, avg: u32, max: u32, window: u32) -> Result<Self> {
        Self { min, avg, max, window, hash_mask: u64::MAX }.checked()
    }

    /// These lengths, if a build can cut by them.
    pub(crate) fn checked(self) -> Result<Self> {
        let Self { min, avg, max, window, .. } = self;
        // A stretch of `window` bytes that crossed two cuts would have a
        // whole chunk inside it, of at most `window - 2` bytes.
        if window < 8 || min < window - 1 || min > avg || avg > max {
            return Err(Error::Invalid("chunk lengths out of order or shorter than the window"));
        }
        Ok(self)
    }

    /// The length of the chunk that starts `data`, or `None` if that takes
    /// more bytes than these: at the end of a file, the rest is the chunk.
    pub fn cut(&self, data: &[u8]) -> Option<usize> {
        let (min, avg, max) = (self.min as usize, self.avg as usize, self.max as usize);
        let bits = avg.next_power_of_two().trailing_zeros();
        // The top bits of the hash depend on the most bytes.
        let strict = ((1u64 << (bits + 1)) - 1) << (63 - bits);
        let lax = ((1u64 << (bits - 1)) - 1) << (65 - bits);
        let end = data.len().min(max);
        let mut hash = 0u64;
        for (at, &byte) in data[..end].iter().enumerate().skip(min) {
            hash = (hash << 1).wrapping_add(GEAR[byte as usize]);
            if hash & (if at < avg { strict } else { lax }) == 0 {
                return Some(at + 1);
            }
        }
        (end == max).then_some(max)
    }

    /// Nominates chunks that may be equal: equal chunks have equal hashes.
    /// The hashes of a build follow from a `seed` of its own, so that files
    /// cannot be made for their chunks to collide.
    pub(crate) fn hash(&self, seed: u64, data: &[u8]) -> u64 {
        let mut hash = mix(seed ^ data.len() as u64);
        let mut words = data.chunks_exact(8);
        for word in &mut words {
            hash = mix(hash ^ u64::from_le_bytes(word.try_into().unwrap())).wrapping_add(1);
        }
        let mut last = [0; 8];
        last[..words.remainder().len()].copy_from_slice(words.remainder());
        mix(hash ^ u64::from_le_bytes(last)) & self.hash_mask
    }

    /// The bytes of the seam between two neighbouring chunks, given the
    /// first one's length and where the second one starts in `data`.
    pub(crate) fn seam<'a>(&self, data: &'a [u8], before: usize, cut: usize) -> &'a [u8] {
        let side = self.window as usize - 1;
        &data[cut - before.min(side)..data.len().min(cut + side)]
    }

    pub(crate) fn words(&self) -> [u32; 4] {
        [self.window, self.min, self.avg, self.max]
    }
}

/// The length of the fixed part of the units section.
pub(crate) const UNITS_HEADER_LEN: usize = 40;

pub(crate) fn group_ends(bytes: &[u8]) -> impl Iterator<Item = (u32, u32)> + '_ {
    bytes.as_chunks::<8>().0.iter().map(|pair| {
        let (files, units) = pair.split_at(4);
        (
            u32::from_le_bytes(files.try_into().unwrap()),
            u32::from_le_bytes(units.try_into().unwrap()),
        )
    })
}

pub(crate) fn unit_header(
    chunking: Chunking,
    count: u32,
    [input_bytes, unique_bytes]: [u64; 2],
) -> Vec<u8> {
    let mut header = Vec::with_capacity(UNITS_HEADER_LEN);
    header.extend(chunking.words().iter().flat_map(|word| word.to_le_bytes()));
    header.extend(
        [u64::from(count), input_bytes, unique_bytes].into_iter().flat_map(u64::to_le_bytes),
    );
    header
}

/// The units of a chunked segment and the files each one is in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnitTable {
    pub chunking: Chunking,
    /// Bytes of all the files, and of the distinct chunks among them. Their
    /// ratio says how much of the corpus repeats.
    pub input_bytes: u64,
    pub unique_bytes: u64,
    /// Where each unit's files start in `files`, and where the last one's end.
    starts: Vec<u64>,
    files: Vec<u32>,
}

impl UnitTable {
    /// Builds the table of `units` units. `walk` must call its argument with
    /// every (file, unit) membership, files ascending, each time it is
    /// called; a unit may come up more than once per file.
    pub fn new(
        chunking: Chunking,
        [input_bytes, unique_bytes]: [u64; 2],
        units: u32,
        walk: impl Fn(&mut dyn FnMut(u32, u32)),
    ) -> Self {
        let mut starts = vec![0u64; units as usize + 2];
        // Counted two slots up, so that filling leaves each start in place.
        walk(&mut |_, unit| starts[unit as usize + 2] += 1);
        for unit in 2..starts.len() {
            starts[unit] += starts[unit - 1];
        }
        let mut files = vec![0; starts[units as usize + 1] as usize];
        walk(&mut |file, unit| {
            let next = &mut starts[unit as usize + 1];
            files[*next as usize] = file;
            *next += 1;
        });
        starts.pop();
        // Drop the repeats, which are neighbours.
        let (mut kept, mut from) = (0, 0);
        for unit in 0..units as usize {
            let to = starts[unit + 1] as usize;
            starts[unit] = kept as u64;
            for at in from..to {
                if at == from || files[at] != files[at - 1] {
                    files[kept] = files[at];
                    kept += 1;
                }
            }
            from = to;
        }
        starts[units as usize] = kept as u64;
        files.truncate(kept);
        Self { chunking, input_bytes, unique_bytes, starts, files }
    }

    pub fn unit_count(&self) -> u32 {
        (self.starts.len() - 1) as u32
    }

    /// Whether every unit is in some file, and only in files with ids below `files`.
    pub(crate) fn files_below(&self, files: u64) -> bool {
        self.starts.windows(2).all(|pair| pair[0] < pair[1])
            && self.files.iter().all(|&file| u64::from(file) < files)
    }

    /// The section's bytes, a piece at a time.
    pub(crate) fn write(&self, mut out: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        out(&unit_header(self.chunking, self.unit_count(), [self.input_bytes, self.unique_bytes]))?;
        let mut bytes = Vec::with_capacity(1 << 16);
        for words in self.starts.chunks(1 << 13) {
            bytes.clear();
            bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
            out(&bytes)?;
        }
        for words in self.files.chunks(1 << 14) {
            bytes.clear();
            bytes.extend(words.iter().flat_map(|word| word.to_le_bytes()));
            out(&bytes)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuts_depend_only_on_the_bytes_since_the_last_one() {
        let chunking = Chunking::new(64, 256, 1024, 32).unwrap();
        let mut state = 7u64;
        let data: Vec<u8> = (0..40_000)
            .map(|_| {
                state = mix(state + 1);
                state as u8
            })
            .collect();
        let cuts = |data: &[u8]| {
            let (mut at, mut lens) = (0, Vec::new());
            while at < data.len() {
                let len = chunking.cut(&data[at..]).unwrap_or(data.len() - at);
                lens.push(len);
                at += len;
            }
            lens
        };
        let lens = cuts(&data);
        assert!(lens[..lens.len() - 1].iter().all(|len| (64..=1024).contains(len)));
        assert!(lens.len() > 40_000 / 1024 && lens.len() < 40_000 / 64);
        // Bytes put in front shift the cuts until they fall in step again.
        let shifted = cuts(&[b"shift".as_slice(), &data].concat());
        assert_eq!(lens[lens.len() - 20..], shifted[shifted.len() - 20..]);
        // A cut found in part of the data is the cut in all of it.
        assert_eq!(chunking.cut(&data[..lens[0]]), Some(lens[0]));
        assert_eq!(chunking.cut(&data[..lens[0] - 1]), None);
        // Bytes that never meet the condition are cut at the longest length.
        assert_eq!(cuts(&[0; 3000]), [1024, 1024, 952]);
    }

    #[test]
    fn a_window_must_fit_between_two_cuts() {
        assert!(Chunking::new(255, 4096, 32768, 256).is_ok());
        assert!(Chunking::new(254, 4096, 32768, 256).is_err());
        // A gram across a cut must be in the seam.
        assert!(Chunking::new(7, 8, 8, 8).is_ok());
        assert!(Chunking::new(7, 8, 8, 7).is_err());
        assert!(Chunking::new(9, 8, 8, 8).is_err());
        assert!(Chunking::new(8, 9, 8, 8).is_err());
        assert_eq!(Chunking::with_average(4096).unwrap(), Chunking::default());
    }

    #[test]
    fn the_table_lists_each_file_of_a_unit_once() {
        let members = [(0, 0), (0, 1), (0, 0), (1, 2), (2, 0), (2, 2), (2, 2)];
        let table = UnitTable::new(Chunking::default(), [9, 5], 4, |add| {
            members.iter().for_each(|&(file, unit)| add(file, unit))
        });
        assert_eq!(table.starts, [0, 2, 3, 5, 5]);
        assert_eq!(table.files, [0, 2, 0, 1, 2]);
    }
}
