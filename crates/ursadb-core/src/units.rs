//! Units: what the rows of a chunked segment point to.
//!
//! A chunked build cuts every file into content-defined chunks and indexes
//! each distinct chunk once, whichever files it is in. An entry then says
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
//! file is a gram of one of its units.
//!
//! Units are the same when their bytes are: a build goes by their SHA-256.
//! It assigns dense ids in no particular order. A build
//! that does not fit in memory starts anew with each piece, and compaction
//! appends the units of each input, so there a unit can occur more than once.

use crate::{Error, Result};

/// Before the units' starts in their section: the window and the shortest,
/// average and longest chunk, u32 each, then the number of units and the
/// bytes of all files and of the distinct chunks, u64 each.
pub(crate) const UNITS_HEADER_LEN: usize = 40;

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
}

impl Default for Chunking {
    fn default() -> Self {
        Self { min: 1 << 10, avg: 4 << 10, max: 32 << 10, window: 256 }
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
        Self { min, avg, max, window }.checked()
    }

    /// These lengths, if a build can cut by them.
    fn checked(self) -> Result<Self> {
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
}
