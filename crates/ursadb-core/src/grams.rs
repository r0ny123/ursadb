//! What a segment indexes: the grams of a byte string.
//!
//! * **g4**, exact 4-grams: every 4 consecutive bytes, at every offset. The
//!   key is the 4 bytes read as a big-endian u32.
//! * **w4**, wide 4-grams: every 8-byte window, at every offset (odd ones
//!   too), that is 4 UTF-16LE code units of printable ASCII: bytes 1, 3, 5
//!   and 7 are zero and bytes 0, 2, 4 and 6 are in `0x20..=0x7e`. The key is
//!   the 4 characters read as a big-endian u32. Other windows have no w4
//!   gram, so a query may use w4 only for windows of this shape and must fall
//!   back to g4 on the raw bytes for anything else.
//! * **g3**, exact 3-grams: every 3 consecutive bytes, at every offset. The
//!   key is the 3 bytes read as a big-endian 24-bit number. Segments index
//!   them for every file, but queries should use them only for literals
//!   shorter than 4 bytes, which have no g4 gram at all.
//!
//! A file belongs to a gram's posting list if and only if the gram occurs in
//! it at least once. Files shorter than a gram have none of that kind.
//!
//! The exception is g4 in a packed or encrypted file, where nearly every 4
//! bytes are new: its g4 lists would take more space than the file. A build
//! that has all the kinds, whole files and all of gram space gives such a
//! file (see `is_packed`) only one g4 gram in eight (`is_sampled`), and
//! lists it under [`PACKED`]. Queries ask it for the sampled g4 grams of a
//! literal and for its g3 grams.

use crate::Kind;

/// The w4 key whose list holds the packed files. No w4 gram has it.
pub const PACKED: u32 = 0;

/// How much of a file decides whether it is packed.
pub(crate) const HEAD: usize = 4 << 20;

/// Whether a file is packed: the first `HEAD` bytes of it, `len` of them, hold
/// at least half as many `distinct` 4-byte windows. Smaller files are not worth
/// it: they are most of the files and little of the index.
pub(crate) fn is_packed(len: usize, distinct: impl FnOnce() -> usize) -> bool {
    len >= 1 << 20 && distinct() >= len / 2
}

/// Whether packed files are listed under this g4 gram.
pub(crate) fn is_sampled(gram: u32) -> bool {
    gram.wrapping_mul(0x9e37_79b9) >> 29 == 0
}

/// Calls `emit` for every gram occurrence in `data`, in offset order.
pub fn scan(data: &[u8], emit: impl FnMut(Kind, u32)) {
    scan_windows::<true>(data, emit);
}

pub(crate) fn scan_windows<const G3: bool>(data: &[u8], mut emit: impl FnMut(Kind, u32)) {
    let mut window = 0u64;
    for (i, &byte) in data.iter().enumerate() {
        window = window << 8 | u64::from(byte);
        if G3 && i >= 2 {
            emit(Kind::G3, window as u32 & 0xff_ffff);
        }
        if i >= 3 {
            emit(Kind::G4, window as u32);
        }
        if i >= 7 {
            if let Some(key) = wide4(window) {
                emit(Kind::W4, key);
            }
        }
    }
}

/// The w4 key of an 8-byte window held big-endian (first byte on top), if it has one.
pub(crate) fn wide4(window: u64) -> Option<u32> {
    if window & 0x00ff_00ff_00ff_00ff != 0 {
        return None;
    }
    let mut key = 0;
    for shift in [56, 40, 24, 8] {
        let c = (window >> shift) as u8;
        if !(0x20..=0x7e).contains(&c) {
            return None;
        }
        key = key << 8 | u32::from(c);
    }
    Some(key)
}
