//! Posting-list codec: LEB128 varints and Elias-Fano.
//!
//! A list is a varint tag `2 * count + codec`, then the ascending file ids in
//! whichever of two codings is smaller (varint on ties):
//!
//! * codec 0: the first id, then each gap to the previous id, as varints;
//! * codec 1: Elias-Fano over the universe `0..file_count`: `count` low parts
//!   of `floor(log2(universe / count))` bits packed LSB first, then a unary
//!   high-bit vector, both rounded up to whole bytes.

use crate::reader::Touched;
use crate::{Error, Result};

#[cfg(test)]
pub fn vlq_len(value: u64) -> usize {
    ((64 - value.leading_zeros()) as usize).div_ceil(7).max(1)
}

#[inline(always)]
pub fn put_vlq(out: &mut Vec<u8>, mut value: u64) {
    if value < 128 {
        out.push(value as u8);
        return;
    }
    if value < 16_384 {
        out.extend_from_slice(&[(value as u8) | 128, (value >> 7) as u8]);
        return;
    }
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Every varint in a segment fits 35 bits: ids, gaps and tags are below 2^33.
pub fn get_vlq(input: &[u8]) -> Result<(u64, usize)> {
    let mut value = 0;
    for (i, &byte) in input.iter().take(5).enumerate() {
        value |= u64::from(byte & 127) << (7 * i);
        if byte < 128 {
            return Ok((value, i + 1));
        }
    }
    Err(Error::Corrupt("truncated or oversized varint"))
}

/// Elias-Fano shape for `n` ascending values below `universe` (`1 <= n <= universe`).
#[derive(Clone, Copy)]
pub struct Ef {
    pub low_bits: usize,
    pub low_bytes: usize,
    pub high_bytes: usize,
}

impl Ef {
    #[inline(always)]
    pub fn new(n: usize, universe: u64) -> Self {
        let ratio = if universe <= u64::from(u32::MAX) {
            u64::from((universe as u32) / (n as u32))
        } else {
            universe / n as u64
        };
        let low_bits = ratio.ilog2() as usize;
        Self {
            low_bits,
            low_bytes: (n * low_bits).div_ceil(8),
            high_bytes: (n + ((universe - 1) >> low_bits) as usize).div_ceil(8),
        }
    }

    pub fn byte_len(self) -> usize {
        self.low_bytes + self.high_bytes
    }

    pub fn encode(self, out: &mut Vec<u8>, values: impl Iterator<Item = u64>) {
        debug_assert!(self.low_bits <= 56);
        let start = out.len();
        out.resize(start + self.byte_len(), 0);
        let (low, high) = out[start..].split_at_mut(self.low_bytes);
        let mask = (1u64 << self.low_bits) - 1;
        let (mut acc, mut acc_bits, mut low_pos) = (0u64, 0usize, 0usize);
        for (i, value) in values.enumerate() {
            if self.low_bits > 0 {
                acc |= (value & mask) << acc_bits;
                acc_bits += self.low_bits;
                while acc_bits >= 8 {
                    low[low_pos] = acc as u8;
                    low_pos += 1;
                    acc >>= 8;
                    acc_bits -= 8;
                }
            }
            let bit = i + (value >> self.low_bits) as usize;
            high[bit / 8] |= 1 << (bit % 8);
        }
        if acc_bits > 0 {
            low[low_pos] = acc as u8;
        }
    }

    /// Decodes at most `n` values from `data`, which must be `byte_len()` long.
    pub fn values(self, data: &[u8], n: usize) -> impl Iterator<Item = u64> + '_ {
        let (low, high) = data.split_at(self.low_bytes);
        set_bits(high).take(n).enumerate().map(move |(i, bit)| {
            ((bit - i) as u64) << self.low_bits | read_low(low, i, self.low_bits)
        })
    }

    /// The index of `value` among the `n` coded values, if it is one of them.
    pub fn position(self, data: &[u8], n: usize, value: u64) -> Option<usize> {
        let (low, high) = data.split_at(self.low_bytes);
        let bucket = (value >> self.low_bits) as usize;
        let wanted = value & ((1 << self.low_bits) - 1);
        // In the high vector a value is a one, preceded by as many zeros as its high part.
        let (mut zeros, mut rank) = (0, 0);
        for &byte in high {
            let ones = byte.count_ones() as usize;
            if zeros + 8 - ones < bucket {
                zeros += 8 - ones;
                rank += ones;
                continue;
            }
            for bit in 0..8 {
                if byte >> bit & 1 == 0 {
                    if zeros == bucket {
                        return None;
                    }
                    zeros += 1;
                    continue;
                }
                if zeros == bucket {
                    let found = (rank < n).then(|| read_low(low, rank, self.low_bits))?;
                    if found >= wanted {
                        return (found == wanted).then_some(rank);
                    }
                }
                rank += 1;
            }
        }
        None
    }
}

/// The `index`-th `width`-bit low part (`width <= 56`); `low` must hold it.
pub fn read_low(low: &[u8], index: usize, width: usize) -> u64 {
    let bit = index * width;
    let mut packed = 0;
    for (j, &byte) in low[bit / 8..(bit + width).div_ceil(8)].iter().enumerate() {
        packed |= u64::from(byte) << (8 * j);
    }
    (packed >> (bit % 8)) & ((1u64 << width) - 1)
}

/// Positions of the set bits of `bytes`, ascending, bit 0 being the lowest bit of byte 0.
pub fn set_bits(bytes: &[u8]) -> impl Iterator<Item = usize> + '_ {
    let mut bytes = bytes.iter().enumerate();
    let (mut at, mut byte) = (0, 0u8);
    std::iter::from_fn(move || {
        while byte == 0 {
            let (i, &next) = bytes.next()?;
            (at, byte) = (i, next);
        }
        let bit = at * 8 + byte.trailing_zeros() as usize;
        byte &= byte - 1;
        Some(bit)
    })
}

/// Bit position of the `rank`-th (zero-based) set bit of `high`.
pub fn select(high: &[u8], mut rank: usize) -> Option<usize> {
    for (i, &byte) in high.iter().enumerate() {
        let ones = byte.count_ones() as usize;
        if rank < ones {
            return set_bits(&high[i..=i]).nth(rank).map(|bit| i * 8 + bit);
        }
        rank -= ones;
    }
    None
}

/// The rank of bit `slot` among the set bits of `bitmap`, if it is set.
pub fn bitmap_rank(bitmap: &[u8], slot: usize) -> Option<usize> {
    let bit = 1u8 << (slot % 8);
    let byte = *bitmap.get(slot / 8)?;
    let before = bitmap[..slot / 8].iter().map(|b| b.count_ones()).sum::<u32>();
    (byte & bit != 0).then(|| (before + (byte & (bit - 1)).count_ones()) as usize)
}

/// Appends one list, reusing `scratch` to avoid a second pass over `ids`.
#[inline]
pub(crate) fn put_list_into(out: &mut Vec<u8>, ids: &[u32], universe: u64, scratch: &mut Vec<u8>) {
    if let [id] = *ids {
        // For one u32, Elias-Fano is at least as long as the varint.
        out.push(2);
        put_vlq(out, u64::from(id));
        return;
    }
    let ef = Ef::new(ids.len(), universe);
    let ef_len = ef.byte_len();
    if ef_len >= ids.len() {
        let max_gap_bytes = if universe <= 128 {
            1
        } else if universe <= 16_384 {
            2
        } else {
            5
        };
        if ids.len() * max_gap_bytes <= ef_len {
            put_vlq(out, (ids.len() as u64) << 1);
            let mut prev = 0u32;
            for &id in ids {
                put_vlq(out, u64::from(id - prev));
                prev = id;
            }
            return;
        }
        scratch.clear();
        scratch.reserve(ef_len + 5);
        let mut prev = 0u32;
        let mut exceeded = false;
        for &id in ids {
            put_vlq(scratch, u64::from(id - prev));
            prev = id;
            if scratch.len() > ef_len {
                exceeded = true;
                break;
            }
        }
        if !exceeded {
            put_vlq(out, (ids.len() as u64) << 1);
            out.extend_from_slice(scratch);
            return;
        }
    }
    put_vlq(out, (ids.len() as u64) << 1 | 1);
    ef.encode(out, ids.iter().map(|&id| u64::from(id)));
}

/// Appends one list. `ids` must be non-empty, strictly ascending and below `universe`.
pub fn put_list(out: &mut Vec<u8>, ids: &[u32], universe: u64) {
    put_list_into(out, ids, universe, &mut Vec::new());
}

/// One encoded posting list, borrowed from a segment.
#[derive(Clone, Copy)]
pub struct Postings<'a> {
    count: usize,
    ef: bool,
    universe: u64,
    body: &'a [u8],
}

impl<'a> Postings<'a> {
    /// Reads the list that starts at `input[0]`; also returns the tag length.
    pub(crate) fn parse(input: &'a [u8], universe: u64) -> Result<(Self, usize)> {
        let (tag, tag_len) = get_vlq(input)?;
        let (count, ef) = ((tag >> 1) as usize, tag & 1 != 0);
        if count == 0 || count as u64 > universe {
            return Err(Error::Corrupt("posting count out of range"));
        }
        let mut body = &input[tag_len..];
        if ef {
            body = body
                .get(..Ef::new(count, universe).byte_len())
                .ok_or(Error::Corrupt("posting list outside its section"))?;
        }
        Ok((Self { count, ef, universe, body }, tag_len))
    }

    /// Number of files in the list; never zero.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Encoded length without the tag.
    pub(crate) fn byte_len(&self) -> Result<usize> {
        if self.ef {
            return Ok(self.body.len());
        }
        self.body
            .iter()
            .enumerate()
            .filter(|(_, &byte)| byte < 128)
            .nth(self.count - 1)
            .map(|(i, _)| i + 1)
            .ok_or(Error::Corrupt("posting list outside its section"))
    }

    /// Asks the system to start reading the list from the file, for a
    /// caller that found it by lookup and is about to decode it.
    pub(crate) fn prefetch(&self) {
        // The varint coding is only used where it is the shorter one. The
        // lookup has read the start of the list already.
        let len = self.body.len().min(Ef::new(self.count, self.universe).byte_len());
        if len > 4096 {
            crate::reader::prefetch(&self.body[..len]);
        }
    }

    /// Replaces `ids` with the list's file ids, ascending.
    pub fn decode(&self, ids: &mut Vec<u32>) -> Result<()> {
        self.decode_counted(ids, &mut Touched::off())
    }

    /// [`decode`](Self::decode), counting the encoded bytes it reads.
    pub(crate) fn decode_counted(&self, ids: &mut Vec<u32>, touched: &mut Touched) -> Result<()> {
        ids.clear();
        ids.reserve(self.count);
        if !self.ef {
            let (mut pos, mut id) = (0, 0);
            for i in 0..self.count {
                let (gap, len) = get_vlq(&self.body[pos..])?;
                id += gap;
                // The range check must come before the cast below: gaps are
                // up to 35 bits, ids must fit the 32-bit universe.
                if (i > 0 && gap == 0) || id >= self.universe {
                    return Err(Error::Corrupt("posting ids not ascending or out of range"));
                }
                ids.push(id as u32);
                pos += len;
            }
            touched.add(&self.body[..pos]);
            return Ok(());
        }
        for id in Ef::new(self.count, self.universe).values(self.body, self.count) {
            if id >= self.universe || ids.last().is_some_and(|&last| u64::from(last) >= id) {
                return Err(Error::Corrupt("posting ids not ascending or out of range"));
            }
            ids.push(id as u32);
        }
        if ids.len() != self.count {
            return Err(Error::Corrupt("missing posting ids"));
        }
        touched.add(self.body);
        Ok(())
    }

    pub fn to_vec(&self) -> Result<Vec<u32>> {
        let mut ids = Vec::new();
        self.decode(&mut ids)?;
        Ok(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_round_trip_in_both_codecs() {
        let universe = 1000u64;
        let cases: [Vec<u32>; 6] = [
            vec![0],
            vec![999],
            vec![3, 500, 501, 998],
            (0..1000).collect(),
            (0..1000).step_by(3).collect(),
            (0..1000).filter(|i| i % 7 != 0).collect(),
        ];
        let mut codecs = [0; 2];
        for ids in cases {
            let mut bytes = Vec::new();
            put_list(&mut bytes, &ids, universe);
            let used = bytes.len();
            bytes.extend([0x80; 3]); // whatever follows must not matter
            let (list, tag_len) = Postings::parse(&bytes, universe).unwrap();
            assert_eq!(list.to_vec().unwrap(), ids);
            assert_eq!(tag_len + list.byte_len().unwrap(), used);
            codecs[usize::from(list.ef)] += 1;
        }
        assert!(codecs[0] > 0 && codecs[1] > 0);
    }

    #[test]
    fn elias_fano_finds_exactly_its_values() {
        for values in [vec![0u64], vec![4095], vec![7, 8, 9, 64, 1000, 4000], (0..4096).collect()] {
            let ef = Ef::new(values.len(), 4096);
            let mut data = Vec::new();
            ef.encode(&mut data, values.iter().copied());
            assert_eq!(ef.values(&data, values.len()).collect::<Vec<_>>(), values);
            for value in 0..4096 {
                let expected = values.binary_search(&value).ok();
                assert_eq!(ef.position(&data, values.len(), value), expected);
            }
        }
        let bitmap = [0b1000_0001, 0, 0b10];
        assert_eq!(set_bits(&bitmap).collect::<Vec<_>>(), [0, 7, 17]);
        assert_eq!((bitmap_rank(&bitmap, 7), bitmap_rank(&bitmap, 17)), (Some(1), Some(2)));
        assert_eq!((bitmap_rank(&bitmap, 8), bitmap_rank(&bitmap, 99)), (None, None));
    }

    /// Which coding wins is part of the format: Elias-Fano only when strictly smaller.
    #[test]
    fn list_coding_ties_go_to_varints() {
        let encode = |ids: &[u32]| {
            let mut bytes = Vec::new();
            put_list(&mut bytes, ids, 16);
            bytes
        };
        // Two ids below 16: two bytes either way.
        assert_eq!(Ef::new(2, 16).byte_len(), 2);
        assert_eq!(encode(&[3, 9]), [2 << 1, 3, 6]);
        // Three ids: Elias-Fano needs two bytes, varints three.
        assert_eq!(Ef::new(3, 16).byte_len(), 2);
        assert_eq!(encode(&[3, 9, 10]), [3 << 1 | 1, 0b10_01_11, 0b1_1001]);
    }

    #[test]
    fn one_id_shortcut_matches_general_size_rule() {
        let mut universes = (1u64..=100).collect::<Vec<_>>();
        for b in 1..=32u32 {
            let pow = 1u64 << b;
            for delta in 0..=3 {
                universes.push(pow.saturating_sub(delta).max(1));
                universes.push((pow + delta).min(1u64 << 32));
            }
        }
        for universe in universes {
            let ef_len = Ef::new(1, universe).byte_len();
            let mut edge_ids = vec![0, universe - 1];
            for step in
                [1, 127, 128, 16_383, 16_384, (1 << 21) - 1, 1 << 21, (1 << 28) - 1, 1 << 28]
            {
                if step < universe {
                    edge_ids.push(step);
                }
            }
            for id in edge_ids {
                assert!(
                    ef_len >= vlq_len(id),
                    "universe {universe}, id {id}: ef_len {ef_len} < vlq {}",
                    vlq_len(id)
                );
            }
        }
    }

    #[test]
    fn varints_round_trip() {
        for value in [0, 1, 127, 128, 16_383, 16_384, (1 << 33) - 1] {
            let mut bytes = Vec::new();
            put_vlq(&mut bytes, value);
            assert_eq!(bytes.len(), vlq_len(value));
            assert_eq!(get_vlq(&bytes).unwrap(), (value, bytes.len()));
        }
        assert!(get_vlq(&[0x80; 5]).is_err());
    }
}
