//! Stable radix sorting for gram keys and packed spill pairs.

/// Sorts by the low `PASSES * log2(BUCKETS)` bits above `key_shift`.
/// Returns whether the sorted values are in the start of `scratch`.
pub(super) fn radix_sort<const PASSES: usize, const BUCKETS: usize, T>(
    values: &mut [T],
    scratch: &mut Vec<T>,
    key_shift: u32,
) -> bool
where
    T: Copy + Default + std::ops::Shr<u32, Output = T> + TryInto<usize>,
{
    if values.len() < 2 {
        return false;
    }
    // A key too wide for the cast has bits above the ones masked here.
    let bucket = |value: T, pass: usize| {
        let key = (value >> key_shift) >> (pass as u32 * BUCKETS.ilog2());
        key.try_into().unwrap_or(usize::MAX) & (BUCKETS - 1)
    };
    let len = values.len();
    let mut counts = [[0usize; BUCKETS]; PASSES];
    for &value in values.iter() {
        for (pass, counts) in counts.iter_mut().enumerate() {
            counts[bucket(value, pass)] += 1;
        }
    }

    if scratch.len() < len {
        scratch.resize(len, T::default());
    }
    let scratch = &mut scratch[..len];
    let last = values[len - 1];
    let mut in_scratch = false;
    for (pass, offsets) in counts.iter_mut().enumerate() {
        if offsets[bucket(last, pass)] == len {
            continue;
        }
        let mut position = 0;
        for offset in offsets.iter_mut() {
            let count = *offset;
            *offset = position;
            position += count;
        }
        let (from, to) =
            if in_scratch { (&*scratch, &mut *values) } else { (&*values, &mut *scratch) };
        for &value in from {
            let next = &mut offsets[bucket(value, pass)];
            to[*next] = value;
            *next += 1;
        }
        in_scratch = !in_scratch;
    }
    in_scratch
}

#[cfg(test)]
mod tests {
    use super::radix_sort;

    #[test]
    fn sorts_full_width_with_a_reused_buffer() {
        let mut scratch = Vec::new();
        for mut values in [
            vec![u32::MAX, 1, 0x8000_0000, 0x401, 0x40_0000, 0, 1],
            vec![0x400001, 0x400000, 0x400001],
            vec![7; 4],
            Vec::new(),
        ] {
            let mut expected = values.clone();
            expected.sort_unstable();
            let in_scratch = radix_sort::<3, 2048, _>(&mut values, &mut scratch, 0);
            let sorted = if in_scratch { &scratch[..values.len()] } else { &values };
            assert_eq!(sorted, expected);
        }
    }

    #[test]
    fn preserves_values_with_equal_suffix_keys() {
        let pairs = |suffix: u32, id: u32| (suffix << 12) | id;
        let mut values = [
            pairs(0xfffff, 4095),
            pairs(0, 7),
            pairs(0x400, 100),
            pairs(0xfffff, 1),
            pairs(0, 0),
            pairs(0x400, 98),
            pairs(0x3ff, 6),
        ];
        let mut expected = values;
        expected.sort_by_key(|pair| pair >> 12);
        let mut scratch = Vec::new();
        let in_scratch = radix_sort::<2, 1024, _>(&mut values, &mut scratch, 12);
        let sorted = if in_scratch { &scratch[..values.len()] } else { &values };
        assert_eq!(sorted, expected);
    }
}
