//! Posting-list codec: LEB128 varints and Elias-Fano.
//!
//! A list is a varint tag `2 * count + codec`, then the ascending file ids in
//! whichever of two codings is smaller (varint on ties):
//!
//! * codec 0: the first id, then each gap to the previous id, as varints;
//! * codec 1: Elias-Fano over the universe `0..file_count`: `count` low parts
//!   of `floor(log2(universe / count))` bits packed LSB first, then a unary
//!   high-bit vector, both rounded up to whole bytes.

use std::ops::Range;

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

/// Appends one list. `ids` must be non-empty, strictly ascending and below `universe`.
#[inline]
pub fn put_list(out: &mut Vec<u8>, ids: &[u32], universe: u64) {
    if let [id] = *ids {
        // For one u32, Elias-Fano is at least as long as the varint.
        out.push(2);
        put_vlq(out, u64::from(id));
        return;
    }
    let ef = Ef::new(ids.len(), universe);
    let ef_len = ef.byte_len();
    let tag = out.len();
    put_vlq(out, (ids.len() as u64) << 1);
    let body = out.len();
    if ef_len >= ids.len() {
        // Write the varints in place and give up once they are longer.
        out.reserve(ef_len + 5);
        let mut prev = 0u32;
        for &id in ids {
            put_vlq(out, u64::from(id - prev));
            prev = id;
            if out.len() - body > ef_len {
                break;
            }
        }
        if out.len() - body <= ef_len {
            return;
        }
        out.truncate(body);
    }
    // The codec bit is the lowest of the tag's first byte, whatever its length.
    out[tag] |= 1;
    ef.encode(out, ids.iter().map(|&id| u64::from(id)));
}

/// One encoded posting list, borrowed from a segment.
#[derive(Clone, Copy)]
pub struct Postings<'a> {
    count: usize,
    ef: bool,
    universe: u64,
    body: &'a [u8],
}

#[derive(Clone, Copy, Default)]
pub(crate) struct PostingCursor {
    index: usize,
    // Byte offset for varints, high bit offset for Elias-Fano.
    pos: usize,
    // Previous id for varints.
    prev: u64,
}

/// Most ids that are looked up in a list one at a time rather than decoding it.
const PROBE_MAX_IDS: usize = 32;

pub(crate) struct PostingRange<'a> {
    pub(crate) posting: Postings<'a>,
    start: PostingCursor,
    count: usize,
}

impl PostingRange<'_> {
    pub(crate) fn count(&self) -> usize {
        self.count
    }

    /// Keeps of the ascending `ids` those in this list, without decoding it,
    /// and returns true; returns false and leaves `ids` alone when decoding
    /// is the cheaper way (a varint list, a slice, or `ids` not short).
    /// Each id costs a scan of the list's high bits, a fraction of decoding it.
    pub(crate) fn retain_in(&self, ids: &mut Vec<u32>, touched: &mut Touched) -> bool {
        let posting = &self.posting;
        if !posting.ef || self.count != posting.count || ids.len() > PROBE_MAX_IDS {
            return false;
        }
        let ef = Ef::new(posting.count, posting.universe);
        touched.add(&posting.body[ef.low_bytes..]);
        ids.retain(|&id| ef.position(posting.body, posting.count, u64::from(id)).is_some());
        true
    }

    pub(crate) fn decode(&self, ids: &mut Vec<u32>, touched: &mut Touched) -> Result<()> {
        if self.count == self.posting.count {
            self.posting.prefetch();
        }
        self.posting.decode_from(self.start, self.count, ids, touched)
    }
}

fn high_bits_from(high: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
    let base = pos / 8 * 8;
    set_bits(&high[pos / 8..]).map(move |bit| base + bit).skip_while(move |&bit| bit < pos)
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

    pub(crate) fn whole(self) -> PostingRange<'a> {
        PostingRange { posting: self, start: PostingCursor::default(), count: self.count }
    }

    /// The entries between two cursors in this list.
    pub(crate) fn between(self, cursors: &Range<PostingCursor>) -> PostingRange<'a> {
        PostingRange {
            posting: self,
            start: cursors.start,
            count: cursors.end.index - cursors.start.index,
        }
    }

    /// Moves a cursor forward to the first entry at or above `bound`.
    pub(crate) fn advance(
        self,
        mut cursor: PostingCursor,
        bound: u32,
        touched: &mut Touched,
    ) -> Result<PostingCursor> {
        let bound = u64::from(bound);
        if cursor.index == self.count {
            return Ok(cursor);
        }
        if !self.ef {
            let start = cursor.pos;
            while cursor.index < self.count {
                let (id, len) = self.varint(cursor)?;
                if id >= bound {
                    touched.add(&self.body[start..cursor.pos + len]);
                    return Ok(cursor);
                }
                cursor = PostingCursor { index: cursor.index + 1, pos: cursor.pos + len, prev: id };
            }
            touched.add(&self.body[start..cursor.pos]);
            return Ok(cursor);
        }

        let ef = Ef::new(self.count, self.universe);
        let (low, high) = self.body.split_at(ef.low_bytes);
        let bucket = bound >> ef.low_bits;
        let start = cursor.pos / 8;
        // The high part of a set bit is the number of zeros before it. Skip
        // whole words until a word could contain the boundary bucket.
        let mut word_end = start;
        for word in high[start..].chunks_exact(8) {
            word_end += 8;
            let word = u64::from_le_bytes(word.try_into().unwrap()) >> (cursor.pos % 8);
            let index = cursor.index + word.count_ones() as usize;
            let pos = (cursor.pos / 8 + 8) * 8;
            if index >= self.count || ((pos - index) as u64) >= bucket {
                break;
            }
            cursor.index = index;
            cursor.pos = pos;
        }
        let mut high_end = high.len();
        let mut lows = cursor.index..cursor.index;
        for bit in high_bits_from(high, cursor.pos) {
            let upper = (bit - cursor.index) as u64;
            if upper >= bucket {
                if lows.is_empty() {
                    lows.start = cursor.index;
                }
                lows.end = cursor.index + 1;
                let id = (upper << ef.low_bits) | read_low(low, cursor.index, ef.low_bits);
                if id >= self.universe {
                    return Err(Error::Corrupt("posting ids not ascending or out of range"));
                }
                if id >= bound {
                    high_end = bit / 8 + 1;
                    break;
                }
            }
            cursor.index += 1;
            cursor.pos = bit + 1;
            if cursor.index == self.count {
                high_end = cursor.pos.div_ceil(8);
                break;
            }
        }
        if bound >= self.universe && cursor.index != self.count {
            return Err(Error::Corrupt("missing posting ids"));
        }
        touched.add(&high[start..high_end.max(word_end)]);
        if !lows.is_empty() {
            touched.add(&low[lows.start * ef.low_bits / 8..(lows.end * ef.low_bits).div_ceil(8)]);
        }
        Ok(cursor)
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
    fn prefetch(&self) {
        // The varint coding is only used where it is the shorter one. The
        // lookup has read the start of the list already.
        let len = self.body.len().min(Ef::new(self.count, self.universe).byte_len());
        if len > 4096 {
            crate::reader::prefetch(&self.body[..len]);
        }
    }

    /// Replaces `ids` with the list's file ids, ascending.
    pub fn decode(&self, ids: &mut Vec<u32>) -> Result<()> {
        self.decode_from(PostingCursor::default(), self.count, ids, &mut Touched::off())
    }

    fn varint(self, cursor: PostingCursor) -> Result<(u64, usize)> {
        let (gap, len) = get_vlq(&self.body[cursor.pos..])?;
        let id = cursor.prev + gap;
        if (cursor.index > 0 && gap == 0) || id >= self.universe {
            return Err(Error::Corrupt("posting ids not ascending or out of range"));
        }
        Ok((id, len))
    }

    fn decode_from(
        &self,
        mut cursor: PostingCursor,
        count: usize,
        ids: &mut Vec<u32>,
        touched: &mut Touched,
    ) -> Result<()> {
        ids.clear();
        ids.reserve(count);
        let start = cursor.pos;
        if !self.ef {
            for _ in 0..count {
                let (id, len) = self.varint(cursor)?;
                ids.push(id as u32);
                cursor = PostingCursor { index: cursor.index + 1, pos: cursor.pos + len, prev: id };
            }
            touched.add(&self.body[start..cursor.pos]);
            return Ok(());
        }
        let ef = Ef::new(self.count, self.universe);
        let (low, high) = self.body.split_at(ef.low_bytes);
        let first = cursor.index;
        for bit in high_bits_from(high, start).take(count) {
            let id = (((bit - cursor.index) as u64) << ef.low_bits)
                | read_low(low, cursor.index, ef.low_bits);
            if id >= self.universe || ids.last().is_some_and(|&last| u64::from(last) >= id) {
                return Err(Error::Corrupt("posting ids not ascending or out of range"));
            }
            ids.push(id as u32);
            cursor.index += 1;
            cursor.pos = bit + 1;
        }
        if ids.len() != count {
            return Err(Error::Corrupt("missing posting ids"));
        }
        if count != 0 {
            touched.add(&low[first * ef.low_bits / 8..(cursor.index * ef.low_bits).div_ceil(8)]);
            touched.add(&high[start / 8..cursor.pos.div_ceil(8)]);
        }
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
    fn posting_ranges_match_decoded_lists() {
        let mut codecs = [0; 2];
        for ids in [
            vec![0, 1, 123, 4095],
            (0..4096).collect(),
            (0..4096).filter(|i| i % 8 == 0 || i % 127 == 0).collect(),
        ] {
            let mut bytes = Vec::new();
            put_list(&mut bytes, &ids, 4096);
            let (list, _) = Postings::parse(&bytes, 4096).unwrap();
            codecs[usize::from(list.ef)] += 1;
            for step in [1, 7, 64, 233] {
                let mut cursor = PostingCursor::default();
                let mut decoded = Vec::new();
                let mut touched = Touched::off();
                for lo in (0..4096).step_by(step * 2) {
                    let hi = (lo + step as u32).min(4096);
                    let start = list.advance(cursor, lo, &mut touched).unwrap();
                    cursor = list.advance(start, hi, &mut touched).unwrap();
                    let range = list.between(&(start..cursor));
                    let index = |bound| ids.partition_point(|&id| id < bound);
                    let expected = &ids[index(lo)..index(hi)];
                    assert_eq!(range.count(), expected.len());
                    range.decode(&mut decoded, &mut touched).unwrap();
                    assert_eq!(decoded, expected);
                }
            }
        }
        assert!(codecs[0] > 0 && codecs[1] > 0);
    }

    #[test]
    fn short_id_sets_are_probed_in_elias_fano_lists_only() {
        let universe = 100_000u64;
        let dense: Vec<u32> = (0..universe as u32).filter(|i| i % 3 != 1).collect();
        let sparse = vec![5, 9, 70_000];
        let wanted: Vec<u32> = (0..PROBE_MAX_IDS as u32).map(|i| i * 3001).collect();
        for (list, probes) in [(&dense, true), (&sparse, false)] {
            let mut bytes = Vec::new();
            put_list(&mut bytes, list, universe);
            let (postings, _) = Postings::parse(&bytes, universe).unwrap();
            assert_eq!(postings.ef, probes);
            let mut ids = wanted.clone();
            let kept: Vec<u32> = wanted.iter().copied().filter(|id| list.contains(id)).collect();
            assert_eq!(postings.whole().retain_in(&mut ids, &mut Touched::off()), probes);
            assert_eq!(ids, if probes { kept } else { wanted.clone() });
            let mut long = (0..=PROBE_MAX_IDS as u32).collect();
            assert!(!postings.whole().retain_in(&mut long, &mut Touched::off()));
        }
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
