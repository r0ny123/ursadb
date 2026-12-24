//! Sets of small numbers.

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

    /// Adds an id if it is one there can be.
    pub fn try_add(&mut self, id: u32) -> bool {
        let word = self.0.get_mut(id as usize / 64);
        word.map(|word| *word |= 1 << (id % 64)).is_some()
    }

    /// Changes the set with a bitmap of the same ids.
    pub fn update_from(&mut self, bitmap: &[u8], with: impl Fn(u64, u64) -> u64) {
        for (word, bits) in self.0.iter_mut().zip(bitmap.chunks(8)) {
            let mut bytes = [0; 8];
            bytes[..bits.len()].copy_from_slice(bits);
            *word = with(*word, u64::from_le_bytes(bytes));
        }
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
