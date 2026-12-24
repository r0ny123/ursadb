//! The two scans worth a version per instruction set, chosen at run time.
//! Every version gives the same output, in the same order.

use crate::layout::{is_sampled, place_of};

#[derive(Clone, Copy)]
pub struct Kernels {
    pub name: &'static str,
    /// Appends a mask per 64 bytes of data: the positions that hold a
    /// printable character and are followed by a zero byte.
    pub(crate) wide_masks: fn(&[u8], &mut Vec<u64>),
    /// Appends the places of the values packed files store, of those that
    /// start in the first `starts` bytes.
    pub(crate) samples: fn(&[u8], usize, &mut Vec<u32>),
}

const PORTABLE: Kernels =
    Kernels { name: "portable", wide_masks: portable::wide_masks, samples: portable::samples };

impl Kernels {
    /// The versions this machine can run, the fastest first.
    pub fn available() -> Vec<Kernels> {
        let mut found = Vec::new();
        #[cfg(target_arch = "x86_64")]
        {
            if is_x86_feature_detected!("avx512bw") && is_x86_feature_detected!("avx512vbmi2") {
                found.push(Kernels {
                    name: "avx512",
                    // SAFETY: the features were detected.
                    wide_masks: |data, out| unsafe { avx512::wide_masks(data, out) },
                    samples: |data, starts, out| unsafe { avx512::samples(data, starts, out) },
                });
            }
            if is_x86_feature_detected!("avx2") {
                found.push(Kernels {
                    name: "avx2",
                    // SAFETY: the feature was detected.
                    wide_masks: |data, out| unsafe { avx2::wide_masks(data, out) },
                    samples: |data, starts, out| unsafe { avx2::samples(data, starts, out) },
                });
            }
        }
        found.push(PORTABLE);
        found
    }
}

/// Whether the 64 bytes at `at`, the byte before them and the three after
/// are all the same: then every value starting here started before.
#[inline(always)]
pub(crate) fn is_run(data: &[u8], at: usize) -> bool {
    let block = &data[at - 1..at + 67];
    block[..8] == block[1..9] && block[1..] == block[..67]
}

mod portable {
    use super::*;

    pub fn wide_masks(data: &[u8], out: &mut Vec<u64>) {
        for start in (0..data.len()).step_by(64) {
            let block = &data[start..data.len().min(start + 65)];
            out.push(block.windows(2).enumerate().fold(0, |mask, (at, pair)| {
                mask | u64::from(pair[0].wrapping_sub(0x20) < 0x5f && pair[1] == 0) << at
            }));
        }
    }

    pub fn samples(data: &[u8], starts: usize, out: &mut Vec<u32>) {
        for start in (0..starts / 64 * 64).step_by(64) {
            if start > 0 && is_run(data, start) {
                continue;
            }
            // The order in which vectors of four-byte lanes meet them.
            for lane in 0..4 {
                sample(data, (start + lane..start + 64).step_by(4), out);
            }
        }
        sample(data, starts / 64 * 64..starts, out);
    }

    pub fn sample(data: &[u8], starts: impl Iterator<Item = usize>, out: &mut Vec<u32>) {
        for at in starts {
            let value = data[at..at + 4].try_into().unwrap();
            if is_sampled(value) {
                out.push(place_of(value));
            }
        }
    }
}

/// The byte orders of four-byte lanes, for shuffles within 16 bytes.
#[cfg(target_arch = "x86_64")]
const SWAP_LANES: i128 = 0x0c0d0e0f_08090a0b_04050607_00010203;

#[cfg(target_arch = "x86_64")]
mod avx512 {
    use super::*;
    use crate::layout::{MULTIPLIER, SAMPLE_BELOW};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx512f,avx512bw")]
    pub fn wide_masks(data: &[u8], out: &mut Vec<u64>) {
        let mut start = 0;
        while start + 65 <= data.len() {
            // SAFETY: 65 bytes from `start` on are in `data`.
            let (bytes, after) = unsafe {
                let at = data.as_ptr().add(start);
                (_mm512_loadu_si512(at.cast()), _mm512_loadu_si512(at.add(1).cast()))
            };
            let shifted = _mm512_sub_epi8(bytes, _mm512_set1_epi8(0x20));
            let printable = _mm512_cmplt_epu8_mask(shifted, _mm512_set1_epi8(0x5f));
            out.push(printable & _mm512_testn_epi8_mask(after, after));
            start += 64;
        }
        portable::wide_masks(&data[start..], out);
    }

    #[target_feature(enable = "avx512f,avx512bw,avx512vbmi2")]
    pub fn samples(data: &[u8], starts: usize, out: &mut Vec<u32>) {
        assert!(starts == 0 || data.len() >= starts + 3);
        out.reserve(starts + 16);
        let multiplier = _mm512_set1_epi32(MULTIPLIER as i32);
        let below = _mm512_set1_epi32(SAMPLE_BELOW as i32);
        // SAFETY: both are 16 bytes of plain data.
        let swap =
            _mm512_broadcast_i32x4(unsafe { std::mem::transmute::<i128, __m128i>(SWAP_LANES) });
        let mut len = out.len();
        for start in (0..starts / 64 * 64).step_by(64) {
            if start > 0 && is_run(data, start) {
                continue;
            }
            for lane in 0..4 {
                // SAFETY: `start + 64 + 3` bytes are in `data`. At most one
                // value per start is stored, and a store writes 16 lanes,
                // which is what was reserved.
                unsafe {
                    let values = _mm512_loadu_si512(data.as_ptr().add(start + lane).cast());
                    let swapped = _mm512_mullo_epi32(_mm512_shuffle_epi8(values, swap), multiplier);
                    let kept = _mm512_cmplt_epu32_mask(swapped, below);
                    let places = _mm512_mullo_epi32(values, multiplier);
                    let packed = _mm512_maskz_compress_epi32(kept, places);
                    _mm512_storeu_si512(out.as_mut_ptr().add(len).cast(), packed);
                    len += kept.count_ones() as usize;
                }
            }
        }
        // SAFETY: the loop above wrote up to `len`.
        unsafe { out.set_len(len) };
        portable::sample(data, starts / 64 * 64..starts, out);
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::*;
    use crate::layout::{MULTIPLIER, SAMPLE_BELOW};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub fn wide_masks(data: &[u8], out: &mut Vec<u64>) {
        let mut start = 0;
        while start + 65 <= data.len() {
            let mut mask = 0;
            for half in 0..2 {
                // SAFETY: 65 bytes from `start` on are in `data`.
                let (bytes, after) = unsafe {
                    let at = data.as_ptr().add(start + 32 * half);
                    (_mm256_loadu_si256(at.cast()), _mm256_loadu_si256(at.add(1).cast()))
                };
                let shifted = _mm256_sub_epi8(bytes, _mm256_set1_epi8(0x20));
                let low = _mm256_min_epu8(shifted, _mm256_set1_epi8(0x5e));
                let printable = _mm256_cmpeq_epi8(low, shifted);
                let zero = _mm256_cmpeq_epi8(after, _mm256_setzero_si256());
                let both = _mm256_movemask_epi8(_mm256_and_si256(printable, zero)) as u32;
                mask |= u64::from(both) << (32 * half);
            }
            out.push(mask);
            start += 64;
        }
        portable::wide_masks(&data[start..], out);
    }

    #[target_feature(enable = "avx2")]
    pub fn samples(data: &[u8], starts: usize, out: &mut Vec<u32>) {
        assert!(starts == 0 || data.len() >= starts + 3);
        let multiplier = _mm256_set1_epi32(MULTIPLIER as i32);
        // SAFETY: both are 16 bytes of plain data.
        let swap = unsafe { std::mem::transmute::<i128, __m128i>(SWAP_LANES) };
        let swap = _mm256_broadcastsi128_si256(swap);
        for start in (0..starts / 64 * 64).step_by(64) {
            if start > 0 && is_run(data, start) {
                continue;
            }
            for lane in 0..4 {
                for from in [start + lane, start + lane + 32] {
                    // SAFETY: `start + 64 + 3` bytes are in `data`.
                    let values = unsafe { _mm256_loadu_si256(data.as_ptr().add(from).cast()) };
                    let swapped = _mm256_mullo_epi32(_mm256_shuffle_epi8(values, swap), multiplier);
                    // Below 2^29 means that the top three bits are zero.
                    let top = _mm256_srli_epi32(swapped, SAMPLE_BELOW.trailing_zeros() as i32);
                    let kept = _mm256_cmpeq_epi32(top, _mm256_setzero_si256());
                    let mut kept = _mm256_movemask_ps(_mm256_castsi256_ps(kept)) as u32;
                    while kept != 0 {
                        let at = from + 4 * kept.trailing_zeros() as usize;
                        out.push(place_of(data[at..at + 4].try_into().unwrap()));
                        kept &= kept - 1;
                    }
                }
            }
        }
        portable::sample(data, starts / 64 * 64..starts, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_version_gives_the_same_output() {
        let mut state = 1u64;
        let mut random = move || {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as usize
        };
        for len in (0..200).chain([1000, 4096, 9999]) {
            let mut data = vec![0u8; len];
            let mut at = 0;
            while at < len {
                // Runs, wide text and noise, so that every branch is taken.
                let end = len.min(at + 1 + random() % 300);
                let (kind, byte) = (random() % 3, random() as u8);
                for (nth, slot) in data[at..end].iter_mut().enumerate() {
                    *slot = [byte, if nth % 2 == 0 { 0x41 } else { 0 }, random() as u8][kind];
                }
                at = end;
            }
            let run = |kernels: &Kernels| {
                let (mut masks, mut samples) = (Vec::new(), Vec::new());
                (kernels.wide_masks)(&data, &mut masks);
                (kernels.samples)(&data, len.saturating_sub(3), &mut samples);
                (masks, samples)
            };
            for kernels in Kernels::available() {
                assert!(run(&kernels) == run(&PORTABLE), "{} at {len} bytes", kernels.name);
            }
        }
    }
}
