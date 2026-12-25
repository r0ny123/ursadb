//! Sets of small numbers.

use std::ops::Range;

/// A set of files, or of the units of a chunked segment.
#[derive(Clone)]
pub(crate) struct Set(pub Vec<u64>);

impl Set {
    pub fn none(len: u32) -> Self {
        Self(vec![0; len.div_ceil(64) as usize])
    }

    pub fn all(len: u32) -> Self {
        let mut all = Self(vec![u64::MAX; len.div_ceil(64) as usize]);
        if !len.is_multiple_of(64) {
            *all.0.last_mut().unwrap() = (1 << (len % 64)) - 1;
        }
        all
    }

    pub fn has(&self, id: u32) -> bool {
        self.0[id as usize / 64] >> (id % 64) & 1 != 0
    }

    pub fn add(&mut self, id: u32) {
        self.0[id as usize / 64] |= 1 << (id % 64);
    }

    pub fn remove(&mut self, id: u32) {
        self.0[id as usize / 64] &= !(1 << (id % 64));
    }

    /// Adds this id and, by a bit for each, those after it. Returns false if
    /// one of them is none there can be.
    #[inline]
    pub fn try_add(&mut self, first: u32, bits: u64) -> bool {
        let (at, shift) = (first as usize / 64, first % 64);
        let mut add = |at: usize, bits: u64| {
            bits == 0 || self.0.get_mut(at).map(|word| *word |= bits).is_some()
        };
        add(at, bits << shift) && add(at + 1, bits >> 1 >> (63 - shift))
    }

    /// Changes the set with a bitmap of the same ids.
    pub fn update_from(&mut self, bitmap: &[u8], with: impl Fn(u64, u64) -> u64) {
        let (words, rest) = bitmap.as_chunks();
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        let words = words.iter().chain([&last]).map(|bytes| u64::from_le_bytes(*bytes));
        self.0.iter_mut().zip(words).for_each(|(word, bits)| *word = with(*word, bits));
    }

    /// From the first one to the last.
    pub fn range(&self) -> Range<u64> {
        let id = |at: usize, bit: u32| 64 * at as u64 + u64::from(bit);
        let first = self.0.iter().position(|&word| word != 0);
        let last = self.0.iter().rposition(|&word| word != 0);
        first.map_or(0, |at| id(at, self.0[at].trailing_zeros()))
            ..last.map_or(0, |at| id(at, 64 - self.0[at].leading_zeros()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.iter().all(|&word| word == 0)
    }

    pub fn len(&self) -> usize {
        self.0.iter().map(|word| word.count_ones() as usize).sum()
    }

    pub fn update(&mut self, other: &Self, with: impl Fn(u64, u64) -> u64) {
        self.0.iter_mut().zip(&other.0).for_each(|(word, &other)| *word = with(*word, other));
    }

    /// Adds what is in both of the others.
    pub fn add_both(&mut self, one: &Self, other: &Self) {
        let both = one.0.iter().zip(&other.0);
        self.0.iter_mut().zip(both).for_each(|(word, (&one, &other))| *word |= one & other);
    }

    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.0.iter().enumerate().flat_map(|(at, &word)| {
            let mut left = word;
            std::iter::from_fn(move || {
                let id = (left != 0).then(|| 64 * at as u32 + left.trailing_zeros());
                left &= left.wrapping_sub(1);
                id
            })
        })
    }
}
