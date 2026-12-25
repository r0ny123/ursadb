//! The scans worth a version per instruction set, chosen at run time. Every
//! version finds the same entries, though one may drop a repeat that
//! another does not.

use crate::layout::*;
use std::ops::Range;

/// Of the table that drops repeats: small files use less of it, because
/// more would not be in the first cache.
const REPEAT_BITS: u32 = 18;
const SLOTS: usize = 1 << REPEAT_BITS;
/// Slots there are at least, so that a slot tells the partition.
const LEAST_BITS: u32 = 12;
/// So many entries are dealt out at once, or a few more.
pub(crate) const FULL: usize = 2048;
const SPARE: usize = 512 + 16;
/// How many bytes behind the last centre a kernel may read.
pub(crate) const BEHIND: usize = 72;

/// Entries that were found, as they are dealt out: the [`key_of`] each, and
/// its partition.
pub(crate) struct Kept {
    pub keys: [u32; FULL + SPARE],
    pub partitions: [u16; FULL + SPARE],
    pub len: usize,
}

/// An entry without its file and its partition: from the top the low 12 bits
/// of its row, the second byte of its value, the first, and 4 bits to spare.
#[inline(always)]
pub(crate) fn key_of(row: u32, first: u8, second: u8) -> u32 {
    row << 20 | u32::from(second) << 12 | u32::from(first) << 4
}
const TAG_MASK: u32 = 15;

/// Knows the entries it saw a moment ago.
///
/// A slot holds the key of the last entry that fell on it, with a tag in the
/// spare bits, another one for every file. Slot and key together tell the
/// partition too, so an entry is dropped only if that very one was seen in
/// the same file.
#[repr(C, align(64))]
pub(crate) struct Repeats {
    slots: [u32; SLOTS],
    /// Less than `SLOTS`.
    mask: u32,
    tag: u32,
    /// How many slots were used since all were empty.
    used: usize,
    /// Here so that it need not be cleared for every scan.
    #[cfg(target_arch = "x86_64")]
    desk: avx512::Desk,
}

/// No key, because no tag has all bits set.
const EMPTY: u32 = u32::MAX;

impl Repeats {
    /// Makes the table ready for use, whatever its memory holds.
    pub fn reset(&mut self) {
        self.slots.fill(EMPTY);
        (self.mask, self.tag, self.used) = (SLOTS as u32 - 1, 0, SLOTS);
    }

    /// Forgets everything for a file or unit of about `len` bytes.
    pub fn next(&mut self, len: usize) {
        let bits = usize::BITS - len.leading_zeros() + 1;
        self.mask = (1 << bits.clamp(LEAST_BITS, REPEAT_BITS)) - 1;
        self.used = self.used.max(self.mask as usize + 1);
        self.tag += 1;
        if self.tag == TAG_MASK {
            self.slots[..self.used].fill(EMPTY);
            (self.tag, self.used) = (0, self.mask as usize + 1);
        }
    }
}

const SCATTER: u32 = 0x85eb_ca77;

/// The slot of an entry.
#[inline(always)]
fn slot_of(key: u32, partition: u32, mask: u32) -> u32 {
    (key.wrapping_mul(SCATTER) >> 14 ^ partition) & mask
}

/// Which rows a scan is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Part {
    All,
    /// Those that are [common](is_common).
    Common,
    /// Those whose number has a low byte below [`SAMPLED`].
    Sampled,
}

/// One row in 64 is enough to tell a packed file.
pub(crate) const SAMPLED: u32 = 4;

type Scan = fn(&[u8], Range<usize>, Part, &mut Repeats, &mut Kept) -> usize;

type Mark = fn(&[u8], &mut [u32; TILE_WORDS]);

#[derive(Clone, Copy)]
pub struct Kernels {
    pub name: &'static str,
    /// Finds the entries of the centres in a range, from the front, until
    /// all are done or `kept` is full, and returns how far it got. There are
    /// two bytes before the first centre and `BEHIND` after the last.
    pub(crate) scan: Scan,
    /// Sets the bits of a tile for all three bytes in a row.
    pub(crate) mark: Mark,
    /// Swaps rows and columns of 8 squares of 64 by 64 bits, side by side.
    pub(crate) transpose: fn(&mut [[u64; 8]; 64]),
}

impl Kernels {
    /// The versions this machine can run, the fastest first.
    pub fn available() -> Vec<Kernels> {
        let mut found = Vec::new();
        #[cfg(target_arch = "x86_64")]
        {
            use std::arch::is_x86_feature_detected as has;
            if has!("avx2") && has!("bmi1") && has!("bmi2") {
                let avx2 = Kernels {
                    name: "avx2",
                    // SAFETY: the machine has what these are compiled for.
                    scan: |data, centres, part, repeats, kept| unsafe {
                        avx2::scan(data, centres, part, repeats, kept)
                    },
                    // SAFETY: as above.
                    mark: |data, tile| unsafe { avx2::mark(data, tile) },
                    // SAFETY: as above.
                    transpose: |squares| unsafe { avx2::transpose(squares) },
                };
                let avx512 = has!("avx512f") && has!("avx512bw") && has!("avx512vl");
                if avx512 && has!("avx512vbmi") && has!("avx512vbmi2") && has!("popcnt") {
                    found.push(Kernels {
                        name: "avx512",
                        // SAFETY: as above.
                        scan: |data, centres, part, repeats, kept| unsafe {
                            avx512::scan(data, centres, part, repeats, kept)
                        },
                        // SAFETY: as above.
                        transpose: |squares| unsafe { avx512::transpose(squares) },
                        // Wider vectors would make `mark` slower.
                        ..avx2
                    });
                }
                found.push(avx2);
            }
        }
        let (scan, mark): (Scan, Mark) = (portable::scan, portable::mark);
        found.push(Kernels { name: "portable", scan, mark, transpose: portable::transpose });
        found
    }
}

/// Whether the 64 centres from `at` on have the entry of the one before: all
/// the bytes they are made of are the same.
#[inline(always)]
fn is_run(data: &[u8], at: usize) -> bool {
    let bytes = &data[at - 2..at + 66];
    bytes[..8] == bytes[1..9] && bytes[1..] == bytes[..67]
}

mod portable {
    use super::*;

    #[inline(always)]
    pub fn scan(
        data: &[u8],
        centres: Range<usize>,
        part: Part,
        repeats: &mut Repeats,
        kept: &mut Kept,
    ) -> usize {
        // Each has a loop of its own, because a compiler makes no vectors of
        // one with the choice in it.
        match part {
            Part::All => scan_part(data, centres, Part::All, repeats, kept),
            Part::Common => scan_part(data, centres, Part::Common, repeats, kept),
            Part::Sampled => scan_part(data, centres, Part::Sampled, repeats, kept),
        }
    }

    /// Written so that a compiler makes vectors of the loops over 64.
    #[inline(always)]
    fn scan_part(
        data: &[u8],
        centres: Range<usize>,
        part: Part,
        repeats: &mut Repeats,
        kept: &mut Kept,
    ) -> usize {
        assert!(centres.start >= 2 && data.len() >= centres.end + BEHIND);
        let (table_mask, tag) = (repeats.mask, repeats.tag);
        let table = &mut repeats.slots;
        let mut at = centres.start;
        while at < centres.end && kept.len < FULL {
            let count = (centres.end - at).min(64);
            if count == 64 && at > centres.start && is_run(data, at) {
                at += 64;
                continue;
            }
            let bytes: &[u8; 68] = data[at - 2..].first_chunk().unwrap();
            at += count;
            let (mut first, mut second, mut used) = ([0u8; 64], [0u8; 64], [0u8; 64]);
            for nth in 0..64 {
                let [a, centre, b] = [1, 2, 3].map(|ahead| bytes[nth + ahead].wrapping_sub(1));
                let before = if centre < a { 0xff } else { 0 };
                let after = if centre <= b { 0xff } else { 0 };
                first[nth] = bytes[nth] & before | bytes[nth + 4] & after & !before;
                second[nth] = bytes[nth + 4] & after & before;
                used[nth] = before | after;
            }
            // Rows in halves of 16 bits, of which a vector holds twice as many.
            let (mut upper, mut lower) = ([0u16; 64], [0u16; 64]);
            if !matches!(part, Part::Common) {
                for nth in 0..64 {
                    let [a, b, c] = [1, 2, 3].map(|ahead| u16::from(bytes[nth + ahead]));
                    let (pair, low, high) =
                        (a | b << 8, MULTIPLIER as u16, (MULTIPLIER >> 16) as u16);
                    let carried = ((u32::from(pair) * u32::from(low)) >> 16) as u16;
                    upper[nth] = pair.wrapping_mul(low);
                    lower[nth] = carried
                        .wrapping_add(pair.wrapping_mul(high))
                        .wrapping_add(c.wrapping_mul(low))
                        & 0xff;
                }
            }
            let (mut keys, mut slots) = ([0u32; 64], [0u32; 64]);
            let mut partitions = [0u16; 64];
            match part {
                Part::All => {
                    for nth in 0..64 {
                        let row = u32::from(upper[nth]) << 8 | u32::from(lower[nth]);
                        let key = key_of(row, first[nth], second[nth]);
                        keys[nth] = key | tag;
                        slots[nth] = slot_of(key, row >> 12, table_mask);
                        partitions[nth] = upper[nth] >> 4;
                    }
                    // What the table knows is not looked at again. That all
                    // are read before one is written makes it fast.
                    let seen = slots.map(|slot| table[slot as usize % SLOTS]);
                    for nth in 0..64 {
                        used[nth] = if seen[nth] != keys[nth] { used[nth] } else { 0 };
                    }
                }
                Part::Common => {
                    for nth in 0..64 {
                        let bytes = [bytes[nth + 1], bytes[nth + 2], bytes[nth + 3]];
                        used[nth] = if is_common(bytes) { used[nth] } else { 0 };
                    }
                }
                Part::Sampled => {
                    for nth in 0..64 {
                        used[nth] = if u32::from(lower[nth]) < SAMPLED { used[nth] } else { 0 };
                    }
                }
            }
            let mut wanted = mask_of(&used) & u64::MAX >> (64 - count);
            let kept_keys: &mut [u32; 64] = kept.keys[kept.len..].first_chunk_mut().unwrap();
            let kept_partitions: &mut [u16; 64] =
                kept.partitions[kept.len..].first_chunk_mut().unwrap();
            let mut len = 0;
            while wanted != 0 {
                let nth = wanted.trailing_zeros() as usize % 64;
                wanted &= wanted - 1;
                let (key, partition, slot) = if matches!(part, Part::All) {
                    (keys[nth], partitions[nth], slots[nth])
                } else {
                    let row = row_of([bytes[nth + 1], bytes[nth + 2], bytes[nth + 3]]);
                    let key = key_of(row, first[nth], second[nth]);
                    (key | tag, (row >> 12) as u16, slot_of(key, row >> 12, table_mask))
                };
                let slot = &mut table[slot as usize % SLOTS];
                kept_keys[len % 64] = key & !TAG_MASK;
                kept_partitions[len % 64] = partition;
                len += usize::from(*slot != key);
                *slot = key;
            }
            kept.len += len;
        }
        at
    }

    /// A bit for each byte, all of which are 0 or 0xff.
    #[inline(always)]
    fn mask_of(bytes: &[u8; 64]) -> u64 {
        // The product moves a bit of each of 8 bytes to the top byte.
        let bits = |word: &[u8; 8]| {
            (u64::from_le_bytes(*word) & 0x8040_2010_0804_0201).wrapping_mul(0x0101_0101_0101_0101)
                >> 56
        };
        let words = bytes.as_chunks::<8>().0.iter().enumerate();
        words.fold(0, |mask, (nth, word)| mask | bits(word) << (8 * nth))
    }

    #[inline(always)]
    pub fn mark(data: &[u8], tile: &mut [u32; TILE_WORDS]) {
        let mut rest = data;
        while let Some(bytes) = rest.first_chunk::<66>() {
            // Vectors do for the first of these loops, not for the second.
            let mut rows = [0; 64];
            for (nth, row) in rows.iter_mut().enumerate() {
                *row = row_of([bytes[nth], bytes[nth + 1], bytes[nth + 2]]);
            }
            let words = rows.map(|row| row / 32);
            for (word, row) in words.iter().zip(rows) {
                tile[*word as usize % TILE_WORDS] |= 1 << (row % 32);
            }
            rest = &rest[64..];
        }
        for bytes in rest.windows(3) {
            let row = row_of([bytes[0], bytes[1], bytes[2]]);
            tile[row as usize / 32] |= 1 << (row % 32);
        }
    }

    #[inline(always)]
    pub fn transpose(squares: &mut [[u64; 8]; 64]) {
        let (mut half, mut mask) = (32, 0xffff_ffffu64);
        while half > 0 {
            for rows in squares.chunks_exact_mut(2 * half) {
                let (upper, lower) = rows.split_at_mut(half);
                for (upper, lower) in upper.iter_mut().zip(lower) {
                    for (upper, lower) in upper.iter_mut().zip(lower) {
                        let swap = (*upper >> half ^ *lower) & mask;
                        *upper ^= swap << half;
                        *lower ^= swap;
                    }
                }
            }
            half /= 2;
            mask ^= mask << half;
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::*;

    #[target_feature(enable = "avx2,bmi2")]
    pub fn mark(data: &[u8], tile: &mut [u32; TILE_WORDS]) {
        portable::mark(data, tile);
    }

    #[target_feature(enable = "avx2,bmi1,bmi2")]
    pub fn scan(
        data: &[u8],
        centres: Range<usize>,
        part: Part,
        repeats: &mut Repeats,
        kept: &mut Kept,
    ) -> usize {
        portable::scan(data, centres, part, repeats, kept)
    }

    #[target_feature(enable = "avx2")]
    pub fn transpose(squares: &mut [[u64; 8]; 64]) {
        portable::transpose(squares);
    }
}

#[cfg(target_arch = "x86_64")]
mod avx512 {
    use super::*;
    use std::arch::x86_64::*;

    /// Centres taken together. That all are looked up before the first is
    /// entered spares the processor from waiting for its own writes.
    const STEP: usize = 512;

    /// What was found of them so far.
    #[repr(C, align(64))]
    pub struct Desk {
        /// The three bytes of the rows, then the two of the values.
        bytes: [[u8; STEP + 64]; 5],
        keys: [u32; STEP + 16],
        slots: [u32; STEP + 16],
        partitions: [u16; STEP + 16],
    }

    #[target_feature(enable = "avx512f,avx512bw,avx512vl,avx512vbmi,avx512vbmi2,popcnt")]
    pub fn scan(
        data: &[u8],
        centres: Range<usize>,
        part: Part,
        repeats: &mut Repeats,
        kept: &mut Kept,
    ) -> usize {
        assert!(centres.start >= 2 && data.len() >= centres.end + BEHIND);
        let whole = centres.start + centres.len() / 64 * 64;
        let mut at = centres.start;
        while at < whole && kept.len < FULL {
            let (end, mut count) = (whole.min(at + STEP), 0);
            while at < end {
                if at == centres.start || !is_run(data, at) {
                    // Where only few rows are wanted, it pays to know them
                    // before anything else.
                    let wanted = match part {
                        Part::All => !0,
                        Part::Common => common(data, at),
                        Part::Sampled => sampled(data, at),
                    };
                    count += values(data, at, wanted, &mut repeats.desk.bytes, count);
                }
                at += 64;
            }
            look_up(count, repeats, kept);
        }
        if at < whole || kept.len >= FULL {
            return at;
        }
        portable::scan(data, at..centres.end, part, repeats, kept)
    }

    #[inline]
    #[target_feature(enable = "avx512f")]
    fn load(bytes: &[u8]) -> __m512i {
        let bytes: &[u8; 64] = bytes.first_chunk().unwrap();
        // SAFETY: as many bytes as are read.
        unsafe { _mm512_loadu_si512(bytes.as_ptr().cast()) }
    }

    /// Which of 64 centres belong to common rows.
    #[target_feature(enable = "avx512f,avx512bw")]
    fn common(data: &[u8], at: usize) -> u64 {
        let [a, b, c] = [0, 1, 2].map(|by| load(&data[at - 1 + by..]));
        let is_text = |bytes| {
            let place = _mm512_sub_epi8(bytes, _mm512_set1_epi8(TEXT[0] as i8));
            _mm512_cmple_epu8_mask(place, _mm512_set1_epi8((TEXT[1] - TEXT[0]) as i8))
        };
        let least = _mm512_min_epu8(a, c);
        is_text(a) & is_text(b) & is_text(c) | _mm512_testn_epi8_mask(least, least)
    }

    /// Which of 64 centres belong to rows whose number has a low byte below
    /// `SAMPLED`.
    #[target_feature(enable = "avx512f,avx512bw,avx512vbmi")]
    fn sampled(data: &[u8], at: usize) -> u64 {
        // For each lane the four bytes from its own on.
        let mut places = [0u8; 64];
        for (nth, place) in places.iter_mut().enumerate() {
            *place = (nth / 4 + nth % 4) as u8;
        }
        let places = load(&places);
        let mut found = 0;
        for start in (0..64).step_by(16) {
            let bytes = _mm512_permutexvar_epi8(places, load(&data[at - 1 + start..]));
            let product = _mm512_mullo_epi32(bytes, _mm512_set1_epi32(MULTIPLIER as i32));
            // The low byte of the row, as in `row_of`, comes to the top.
            let low = _mm512_slli_epi32::<8>(product);
            let mask = _mm512_cmplt_epu32_mask(low, _mm512_set1_epi32((SAMPLED << 24) as i32));
            found |= u64::from(mask) << start;
        }
        found
    }

    /// Writes the bytes that the entries of 64 centres are made of behind
    /// the first `count`, and returns how many of them have an entry.
    #[target_feature(enable = "avx512f,avx512bw,avx512vbmi2,popcnt")]
    fn values(
        data: &[u8],
        at: usize,
        wanted: u64,
        out: &mut [[u8; STEP + 64]; 5],
        count: usize,
    ) -> usize {
        let bytes: &[u8; 68] = data[at - 2..].first_chunk().unwrap();
        let ahead = |by: usize| load(&bytes[by..]);
        let [before, a, centre, b, after] = [ahead(0), ahead(1), ahead(2), ahead(3), ahead(4)];
        let one = _mm512_set1_epi8(1);
        let rank = _mm512_sub_epi8(centre, one);
        let has_before = _mm512_cmplt_epu8_mask(rank, _mm512_sub_epi8(a, one));
        let has_after = _mm512_cmple_epu8_mask(rank, _mm512_sub_epi8(b, one));
        let first = _mm512_mask_blend_epi8(has_before, after, before);
        let second = _mm512_maskz_mov_epi8(has_before & has_after, after);
        let used = (has_before | has_after) & wanted;
        for (out, bytes) in out.iter_mut().zip([a, centre, b, first, second]) {
            let packed = _mm512_maskz_compress_epi8(used, bytes);
            let out = &mut out[count..count + 64];
            // SAFETY: as many bytes as are written.
            unsafe { _mm512_storeu_si512(out.as_mut_ptr().cast(), packed) };
        }
        used.count_ones() as usize
    }

    /// Adds the first `count` entries on the desk to `kept`, but for those
    /// seen before.
    #[target_feature(enable = "avx512f,avx512bw,avx512vl,avx512vbmi2,popcnt")]
    fn look_up(count: usize, repeats: &mut Repeats, kept: &mut Kept) {
        let Repeats { slots, mask, tag, desk, .. } = repeats;
        assert!((*mask as usize) < SLOTS);
        let all = |number: u32| _mm512_set1_epi32(number as i32);
        let mut new = 0;
        for start in (0..count).step_by(16) {
            let live = u16::MAX >> (start + 16).saturating_sub(count);
            let bytes = |nth: usize| {
                let from = &desk.bytes[nth][start..start + 16];
                // SAFETY: as many bytes as are read.
                _mm512_cvtepu8_epi32(unsafe { _mm_loadu_si128(from.as_ptr().cast()) })
            };
            let row = _mm512_or_si512(bytes(0), _mm512_slli_epi32::<8>(bytes(1)));
            let row = _mm512_or_si512(row, _mm512_slli_epi32::<16>(bytes(2)));
            // As in `row_of`, but the number is in the upper 24 bits.
            let turn = _mm512_set4_epi32(0x0d0c_0e0f, 0x0908_0a0b, 0x0504_0607, 0x0100_0203);
            let row = _mm512_shuffle_epi8(_mm512_mullo_epi32(row, all(MULTIPLIER)), turn);
            let value = _mm512_slli_epi32::<4>(bytes(3));
            let value = _mm512_or_si512(value, _mm512_slli_epi32::<12>(bytes(4)));
            // The value, and 12 bits of the row.
            let key = _mm512_ternarylogic_epi32::<0xf8>(
                value,
                _mm512_slli_epi32::<12>(row),
                all(0xfff0_0000),
            );
            let partition = _mm512_srli_epi32::<20>(row);
            let hash = _mm512_srli_epi32::<14>(_mm512_mullo_epi32(key, all(SCATTER)));
            let slot = _mm512_and_si512(_mm512_xor_si512(hash, partition), all(*mask));
            let key = _mm512_or_si512(key, all(*tag));
            let table = slots.as_ptr().cast();
            // SAFETY: a slot is at most `mask`, which is in the table.
            let seen = unsafe { _mm512_mask_i32gather_epi32::<4>(key, live, slot, table) };
            let unseen = _mm512_cmpneq_epi32_mask(seen, key);
            let store = |out: &mut [u32], numbers| {
                let out = &mut out[new..new + 16];
                let packed = _mm512_maskz_compress_epi32(unseen, numbers);
                // SAFETY: as many bytes as are written.
                unsafe { _mm512_storeu_si512(out.as_mut_ptr().cast(), packed) };
            };
            store(&mut desk.keys, key);
            store(&mut desk.slots, slot);
            let packed = _mm512_cvtepi32_epi16(_mm512_maskz_compress_epi32(unseen, partition));
            let out = &mut desk.partitions[new..new + 16];
            // SAFETY: as many bytes as are written.
            unsafe { _mm256_storeu_si256(out.as_mut_ptr().cast(), packed) };
            new += unseen.count_ones() as usize;
        }
        // The same may be among them twice.
        let places = desk.slots[..new].iter().zip(&desk.partitions);
        let keys: &mut [u32; STEP] = kept.keys[kept.len..].first_chunk_mut().unwrap();
        let partitions: &mut [u16; STEP] = kept.partitions[kept.len..].first_chunk_mut().unwrap();
        let mut len = 0;
        for (&key, (&slot, &partition)) in desk.keys.iter().zip(places) {
            let slot = &mut slots[slot as usize % SLOTS];
            keys[len % STEP] = key & !TAG_MASK;
            partitions[len % STEP] = partition;
            len += usize::from(*slot != key);
            *slot = key;
        }
        kept.len += len;
    }

    #[target_feature(enable = "avx512f")]
    pub fn transpose(squares: &mut [[u64; 8]; 64]) {
        portable::transpose(squares);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The entries of these centres, one after another.
    pub fn entries(data: &[u8], centres: Range<usize>, part: Part) -> BTreeSet<(u32, u16)> {
        let entry = |at: usize| {
            let [before, a, centre, b, after] = data[at - 2..=at + 2].try_into().unwrap();
            let bytes = [a, centre, b];
            let row = row_of(bytes);
            let (first, second) = match Sides::of([a, centre, b]) {
                Sides { before: true, after: true } => (before, after),
                Sides { before: true, .. } => (before, 0),
                Sides { after: true, .. } => (after, 0),
                _ => return None,
            };
            let wanted = match part {
                Part::All => true,
                Part::Common => is_common(bytes),
                Part::Sampled => row % 256 < SAMPLED,
            };
            wanted.then(|| (key_of(row, first, second), (row >> 12) as u16))
        };
        centres.filter_map(entry).collect()
    }

    #[test]
    fn every_version_finds_every_entry() {
        let mut state = 1u64;
        let mut random = move || {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as usize
        };
        // SAFETY: both are plain numbers, for which zeros will do.
        let (mut repeats, mut kept) = unsafe {
            (Box::<Repeats>::new_zeroed().assume_init(), Box::<Kept>::new_zeroed().assume_init())
        };
        repeats.reset();
        for len in (0..200).chain([1000, 4096, 9999, 70_000, 300_000]) {
            // Zeros around it, as around a file.
            let mut data = vec![0u8; 2 + len + BEHIND];
            let mut at = 0;
            while at < len {
                // Runs, wide text, words and noise, so that every branch is taken.
                let end = len.min(at + 1 + random() % 300);
                let (kind, byte) = (random() % 4, [0, random() as u8][random() % 2]);
                for (nth, slot) in data[2 + at..2 + end].iter_mut().enumerate() {
                    let wide = if nth % 2 == 0 { b'A' + random() as u8 % 4 } else { 0 };
                    *slot = [byte, wide, b"\0\x01ab"[random() % 4], random() as u8][kind];
                }
                at = end;
            }
            for kernels in Kernels::available() {
                for part in [Part::All, Part::Common, Part::Sampled] {
                    repeats.next(len);
                    let (mut at, end) = (2 + random() % 70.min(len + 1), 2 + len);
                    let expected = entries(&data, at..end, part);
                    let mut found = Vec::new();
                    while at < end {
                        kept.len = 0;
                        at = (kernels.scan)(&data, at..end, part, &mut repeats, &mut kept);
                        assert!(at <= end && kept.len <= FULL + 512);
                        let partitions = kept.partitions[..kept.len].iter().copied();
                        found.extend(kept.keys[..kept.len].iter().copied().zip(partitions));
                    }
                    let distinct: BTreeSet<_> = found.iter().copied().collect();
                    assert!(distinct == expected, "{} at {len} bytes, {part:?}", kernels.name);
                    // The table is large enough to drop most repeats.
                    assert!(4 * found.len() <= 5 * distinct.len() + 64, "{len}: {}", found.len());
                }
            }
        }
    }

    #[test]
    fn a_square_is_turned() {
        let mut state = 1u64;
        let squares: [[u64; 8]; 64] = std::array::from_fn(|_| {
            std::array::from_fn(|_| {
                state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
                state ^ state >> 31
            })
        });
        for kernels in Kernels::available() {
            let mut turned = squares;
            (kernels.transpose)(&mut turned);
            for (row, column, square) in (0..64 * 64 * 8).map(|n| (n / 512, n / 8 % 64, n % 8)) {
                let bit = squares[row][square] >> column & 1;
                assert_eq!(turned[column][square] >> row & 1, bit, "{}", kernels.name);
            }
        }
    }
}
