//! The segment's bytes: the numbers rows are built from, the header, and the
//! codings of long rows. See the crate documentation for the whole picture.

use crate::set::Set;
use crate::{Error, Result};
use sha2::{Digest, Sha256};

pub(crate) const PAGE: usize = 4096;
pub(crate) const PAGE_U64: u64 = PAGE as u64;

/// Rows are split by their top 12 bits into the units of work of a builder.
pub(crate) const PARTITIONS: usize = 4096;
/// A partition's share of the 24-bit row space.
pub(crate) const PARTITION_ROWS: usize = 4096;
/// The directory has a byte per row and one offset for this many rows.
pub(crate) const GROUP_ROWS: usize = 64;
/// Directory entry of a group: file offset u64, then the number of long
/// records before it, u32.
pub(crate) const GROUP_LEN: usize = 12;
/// In the row counts: the count did not fit and is in a long record.
pub(crate) const COUNT_ESCAPE: u32 = 255;
/// Long record: entry count u32, then the row's bytes u32, top bit set if
/// the row is sorted by suffix.
pub(crate) const LONG_LEN: usize = 8;
pub(crate) const BY_SUFFIX: u32 = 1 << 31;
/// Rows of a large segment with this many entries are sorted by suffix.
pub(crate) const BY_SUFFIX_ENTRIES: u32 = 2048;
/// The offsets in front of a row sorted by suffix.
pub(crate) const SUFFIX_TABLE: usize = 257 * 4;
/// Row bits of a large segment, and of one with at most `SMALL_ENTRIES`
/// entries, for which a directory of 2^24 rows would be most of its size.
pub(crate) const LARGE_ROW_BITS: u32 = 24;
pub(crate) const SMALL_ROW_BITS: u32 = 18;
const SMALL_ENTRIES: u64 = 16 << 20;

/// How much of a packed file one tile covers. A tile also holds what starts
/// in the next `OVERLAP` bytes, so that no literal falls between two.
pub(crate) const TILE: usize = 4 << 20;
/// Literals are looked for in tiles this many bytes at a time at most.
pub(crate) const OVERLAP: usize = 256;

/// Multiplying by an odd number permutes the 32-bit values, and the low 24
/// bits of the product depend on the low 24 bits of the value only.
pub(crate) const MULTIPLIER: u32 = 0x9e37_79b9;
/// Of a packed file only the values are stored whose product, taken with
/// the bytes the other way round, is below this: one in eight.
pub(crate) const SAMPLE_BELOW: u32 = 1 << 29;

/// Where a four-byte value is stored: the low 24 bits are its row and come
/// from its first three bytes, the top 8 bits are its suffix.
pub(crate) fn place_of(value: [u8; 4]) -> u32 {
    u32::from_le_bytes(value).wrapping_mul(MULTIPLIER)
}

pub(crate) fn row_of(place: u32) -> u32 {
    place & 0xff_ffff
}

/// Whether packed files store this value.
pub(crate) fn is_sampled(value: [u8; 4]) -> bool {
    u32::from_be_bytes(value).wrapping_mul(MULTIPLIER) < SAMPLE_BELOW
}

fn printable(byte: u8) -> bool {
    (0x20..=0x7e).contains(&byte)
}

/// The value under which eight bytes are also stored that are four printable
/// UTF-16LE characters: those with the high bits set, which plain text
/// never has.
pub(crate) fn wide_value(bytes: [u8; 8]) -> Option<[u8; 4]> {
    let [a, 0, b, 0, c, 0, d, 0] = bytes else {
        return None;
    };
    [a, b, c, d].iter().all(|&byte| printable(byte)).then(|| [a, b, c, d].map(|byte| byte | 0x80))
}

pub(crate) fn row_bits_for(entries: u64) -> u32 {
    if entries <= SMALL_ENTRIES {
        SMALL_ROW_BITS
    } else {
        LARGE_ROW_BITS
    }
}

pub(crate) fn id_width(columns: u32) -> usize {
    match columns {
        0..=0x1_0000 => 2,
        0x1_0001..=0x100_0000 => 3,
        _ => 4,
    }
}

/// The bytes of a row of tiles. Wide rows are padded so that a few of them
/// make whole pages.
pub(crate) fn tile_row_len(tiles: u32) -> usize {
    let len = tiles.div_ceil(8) as usize;
    if len < PAGE {
        len
    } else {
        len.next_multiple_of(PAGE / 8)
    }
}

pub(crate) fn le32(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

pub(crate) fn le64(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().unwrap())
}

/// The sections of a segment, in the order of their ids in the header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Section {
    Rows,
    Counts,
    Groups,
    Long,
    Tiles,
    TileFiles,
    Sizes,
    CatalogIds,
    Hashes,
    Units,
    Tails,
    PageSums,
    SumSums,
}

pub(crate) const SECTIONS: usize = 13;
pub const SECTION_NAMES: [&str; SECTIONS] = [
    "rows",
    "row counts",
    "row groups",
    "long rows",
    "tiles",
    "tile files",
    "sizes",
    "catalog ids",
    "sha256",
    "units",
    "tails",
    "page checksums",
    "checksums of checksums",
];

/// Where a section lies.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent {
    pub offset: u64,
    pub len: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Header {
    pub files: u32,
    /// What the ids in the rows are below: files, or the units of a chunked segment.
    pub columns: u32,
    pub tiles: u32,
    pub row_bits: u32,
    pub entries: u64,
    pub chunked: bool,
    pub sections: [Extent; SECTIONS],
    /// Names what the segment was made from.
    pub source: [u8; 32],
    pub digest: [u8; 32],
}

const FIELDS_AT: usize = 32 + 24 * SECTIONS;
const SOURCE_AT: usize = FIELDS_AT + 40;
const DIGEST_AT: usize = SOURCE_AT + 32;
const HEADER_LEN: usize = DIGEST_AT + 32;

impl Header {
    pub fn section(&self, section: Section) -> Extent {
        self.sections[section as usize]
    }

    /// The first page behind the rows and tiles, which a fast copy leaves out.
    pub fn tables_start(&self) -> u64 {
        self.section(Section::Counts).offset
    }

    /// The header page, sealed with the digest over it and `sum_sums`.
    pub fn encode(&mut self, sum_sums: &[u8]) -> [u8; PAGE] {
        let mut page = [0; PAGE];
        let mut put = |at: usize, bytes: &[u8]| page[at..at + bytes.len()].copy_from_slice(bytes);
        put(0, &crate::MAGIC);
        put(8, &crate::VERSION.to_le_bytes());
        put(10, &(SECTIONS as u16).to_le_bytes());
        put(12, &self.capabilities().to_le_bytes());
        put(16, &u64::from(self.files).to_le_bytes());
        put(24, &self.file_len().to_le_bytes());
        for (id, extent) in self.sections.iter().enumerate() {
            put(32 + 24 * id, &(id as u32).to_le_bytes());
            put(40 + 24 * id, &extent.offset.to_le_bytes());
            put(48 + 24 * id, &extent.len.to_le_bytes());
        }
        let numbers = [self.columns, self.tiles, self.row_bits, TILE as u32];
        let numbers = numbers.into_iter().chain([OVERLAP as u32, MULTIPLIER, SAMPLE_BELOW, 0]);
        put(FIELDS_AT, &numbers.flat_map(u32::to_le_bytes).collect::<Vec<_>>());
        put(FIELDS_AT + 32, &self.entries.to_le_bytes());
        put(SOURCE_AT, &self.source);
        self.digest = digest(&page, sum_sums);
        page[DIGEST_AT..HEADER_LEN].copy_from_slice(&self.digest);
        page
    }

    pub fn capabilities(&self) -> u32 {
        let chunked = if self.chunked { crate::CAP_UNITS } else { 0 };
        let packed = if self.tiles > 0 { crate::CAP_PACKED } else { 0 };
        crate::CAP_ALL | chunked | packed
    }

    fn file_len(&self) -> u64 {
        let last = self.section(Section::SumSums);
        last.offset + last.len
    }

    /// Reads a header page. Its digest is checked by [`Header::check`].
    pub fn decode(page: &[u8], file_len: u64) -> Result<Self> {
        if page.len() < 8 {
            return Err(Error::Truncated);
        }
        if page[..8] != crate::MAGIC {
            return Err(Error::BadMagic);
        }
        if page.len() < 10 {
            return Err(Error::Truncated);
        }
        let version = u16::from_le_bytes([page[8], page[9]]);
        if version != crate::VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        if page.len() < PAGE || le64(&page[24..]) != file_len {
            return Err(Error::Truncated);
        }
        let mut sections = [Extent::default(); SECTIONS];
        for (id, extent) in sections.iter_mut().enumerate() {
            *extent =
                Extent { offset: le64(&page[40 + 24 * id..]), len: le64(&page[48 + 24 * id..]) };
            if extent.offset.checked_add(extent.len).is_none_or(|end| end > file_len) {
                return Err(Error::Corrupt("section outside the file"));
            }
        }
        let number = |nth: usize| le32(&page[FIELDS_AT + 4 * nth..]);
        let header = Self {
            files: u32::try_from(le64(&page[16..]))
                .map_err(|_| Error::Corrupt("file count too large"))?,
            columns: number(0),
            tiles: number(1),
            row_bits: number(2),
            entries: le64(&page[FIELDS_AT + 32..]),
            chunked: le32(&page[12..]) & crate::CAP_UNITS != 0,
            sections,
            source: page[SOURCE_AT..DIGEST_AT].try_into().unwrap(),
            digest: page[DIGEST_AT..HEADER_LEN].try_into().unwrap(),
        };
        // One spelling per header, which also refuses other constants,
        // capability bits and section tables than this version has.
        let mut again = header.clone();
        let mut expected = again.encode(&[]);
        expected[DIGEST_AT..HEADER_LEN].copy_from_slice(&header.digest);
        if expected != *page {
            return Err(Error::Corrupt("header fields"));
        }
        header.check_lengths()?;
        Ok(header)
    }

    /// Checks that every section has the length its contents need.
    fn check_lengths(&self) -> Result<()> {
        let (files, tiles) = (u64::from(self.files), u64::from(self.tiles));
        if ![SMALL_ROW_BITS, LARGE_ROW_BITS].contains(&self.row_bits) {
            return Err(Error::Corrupt("row bits"));
        }
        let rows = 1u64 << self.row_bits;
        let expected = [
            (Section::Counts, rows),
            (Section::Groups, rows / GROUP_ROWS as u64 * GROUP_LEN as u64),
            (Section::Tiles, (tile_row_len(self.tiles) as u64) << LARGE_ROW_BITS),
            (Section::TileFiles, 4 * tiles),
            (Section::Sizes, 8 * files),
            (Section::CatalogIds, 8 * files),
            (Section::Hashes, 32 * files),
            (Section::PageSums, 4 * (self.section(Section::PageSums).offset / PAGE_U64)),
            (Section::SumSums, 4 * self.section(Section::PageSums).len.div_ceil(PAGE_U64)),
        ];
        let ordered = [Section::Counts, Section::PageSums, Section::SumSums]
            .map(|section| self.section(section).offset);
        if expected.iter().any(|&(section, len)| self.section(section).len != len)
            || !self.section(Section::Long).len.is_multiple_of(LONG_LEN as u64)
            || !self.section(Section::Tails).len.is_multiple_of(8)
            || (self.section(Section::Units).len != 0) != self.chunked
            || (!self.chunked && self.columns != self.files)
            || (self.chunked && self.tiles != 0)
            || !ordered.is_sorted()
            || ordered.iter().any(|offset| !offset.is_multiple_of(PAGE_U64))
        {
            return Err(Error::Corrupt("section lengths"));
        }
        Ok(())
    }

    /// Checks the digest, which stands for the whole segment: it covers the
    /// header and the checksums of the page checksums.
    pub fn check(&self, page: &[u8], sum_sums: &[u8]) -> Result<()> {
        let mut blank: [u8; PAGE] = page.try_into().map_err(|_| Error::Truncated)?;
        blank[DIGEST_AT..HEADER_LEN].fill(0);
        match digest(&blank, sum_sums) == self.digest {
            true => Ok(()),
            false => Err(Error::Checksum("header".into())),
        }
    }
}

fn digest(page: &[u8; PAGE], sum_sums: &[u8]) -> [u8; 32] {
    Sha256::new().chain_update(page).chain_update(sum_sums).finalize().into()
}

/// First byte of a list in a row sorted by suffix: how its ids are coded.
const LIST_PLAIN: u8 = 0;
const LIST_BITMAP: u8 = 1;
/// The number of ids, u32, then for every 64 of them a byte that says how many
/// bits each takes, and in that many the ids skipped since the one before.
const LIST_GAPS: u8 = 2;
const GAPS: usize = 64;

/// Appends one suffix's list, coded in the way that is smallest, and returns
/// how many ids that are. Gaps take time to sort for and are only tried if
/// `gaps`.
pub(crate) fn put_list(out: &mut Vec<u8>, ids: &mut [u32], columns: u32, gaps: bool) -> usize {
    if ids.is_empty() {
        return 0;
    }
    let mut last = 0;
    if gaps && !ids.is_sorted() && ids.len() >= columns as usize / 256 {
        // Many ids are sorted faster like this.
        let mut set = Set::none(columns);
        ids.iter().for_each(|&id| set.add(id));
        for (nth, id) in set.ids().enumerate() {
            (last, ids[nth]) = (nth, id);
        }
    } else {
        if gaps && !ids.is_sorted() {
            ids.sort_unstable();
        }
        for at in 1..ids.len() {
            last += usize::from(ids[at] != ids[last]);
            ids[last] = ids[at];
        }
    }
    let ids = &ids[..last + 1];
    let (start, width) = (out.len(), id_width(columns));
    let bitmap = columns.div_ceil(8) as usize;
    if gaps {
        put_gaps(out, ids);
        if out.len() - start <= bitmap.min(ids.len() * width) {
            return ids.len();
        }
        out.truncate(start);
    }
    if bitmap <= ids.len() * width {
        out.push(LIST_BITMAP);
        out.resize(start + 1 + bitmap, 0);
        for &id in ids.iter() {
            out[start + 1 + id as usize / 8] |= 1 << (id % 8);
        }
    } else {
        out.push(LIST_PLAIN);
        match width {
            2 => put_ids::<2>(out, ids),
            3 => put_ids::<3>(out, ids),
            _ => put_ids::<4>(out, ids),
        }
    }
    ids.len()
}

fn put_ids<const WIDTH: usize>(out: &mut Vec<u8>, ids: &[u32]) {
    let start = out.len();
    out.resize(start + WIDTH * ids.len(), 0);
    for (slot, id) in out[start..].as_chunks_mut().0.iter_mut().zip(ids) {
        *slot = *id.to_le_bytes().first_chunk::<WIDTH>().unwrap();
    }
}

fn put_gaps(out: &mut Vec<u8>, ids: &[u32]) {
    out.push(LIST_GAPS);
    out.extend((ids.len() as u32).to_le_bytes());
    let mut next = 0;
    for ids in ids.chunks(GAPS) {
        let mut gaps = [0; GAPS];
        for (gap, id) in gaps.iter_mut().zip(ids) {
            *gap = id - next;
            next = id + 1;
        }
        let bits = 32 - gaps.iter().fold(0, |all, gap| all | gap).leading_zeros() as usize;
        out.push(bits as u8);
        let (mut word, mut filled) = (0u64, 0);
        for gap in &gaps[..ids.len()] {
            word |= u64::from(*gap) << filled;
            filled += bits;
            if filled >= 32 {
                out.extend_from_slice(&(word as u32).to_le_bytes());
                word >>= 32;
                filled -= 32;
            }
        }
        out.extend_from_slice(&word.to_le_bytes()[..filled.div_ceil(8)]);
    }
}

/// The bitmap that a list written by [`put_list`] is, if it is one.
pub(crate) fn bitmap_of(list: &[u8], columns: u32) -> Option<&[u8]> {
    let bitmap = list.strip_prefix(&[LIST_BITMAP])?;
    (bitmap.len() == columns.div_ceil(8) as usize).then_some(bitmap)
}

/// Calls `each` for the ids of a list written by [`put_list`].
pub(crate) fn read_list(
    list: &[u8],
    columns: u32,
    mut each: impl FnMut(u32) -> Result<()>,
) -> Result<()> {
    let Some((&coding, body)) = list.split_first() else {
        return Ok(());
    };
    let width = id_width(columns);
    match coding {
        LIST_PLAIN if !body.is_empty() && body.len().is_multiple_of(width) => {
            body.chunks_exact(width).try_for_each(|id| {
                let mut word = [0; 4];
                word[..width].copy_from_slice(id);
                each(u32::from_le_bytes(word))
            })
        }
        LIST_BITMAP => {
            let bitmap = bitmap_of(list, columns).ok_or(Error::Corrupt("list of a suffix"))?;
            for (at, &byte) in bitmap.iter().enumerate() {
                let mut bits = byte;
                while bits != 0 {
                    each(8 * at as u32 + bits.trailing_zeros())?;
                    bits &= bits - 1;
                }
            }
            Ok(())
        }
        LIST_GAPS => read_gaps(body, each),
        _ => Err(Error::Corrupt("list of a suffix")),
    }
}

fn read_gaps(body: &[u8], mut each: impl FnMut(u32) -> Result<()>) -> Result<()> {
    let bad = || Error::Corrupt("list of a suffix");
    let (count, mut body) = body.split_first_chunk().ok_or_else(bad)?;
    let (mut left, mut next) = (u32::from_le_bytes(*count) as usize, 0u64);
    while left > 0 {
        let count = left.min(GAPS);
        left -= count;
        let (&bits, rest) = body.split_first().filter(|(&bits, _)| bits <= 32).ok_or_else(bad)?;
        let bits = bits as usize;
        let (packed, rest) = rest.split_at_checked((count * bits).div_ceil(8)).ok_or_else(bad)?;
        body = rest;
        // With room to read eight bytes from any of them.
        let mut padded = [0; 4 * GAPS + 8];
        padded[..packed.len()].copy_from_slice(packed);
        for nth in 0..count {
            let word = le64(&padded[nth * bits / 8..]) >> (nth * bits % 8);
            let id = next + (word & ((1 << bits) - 1));
            each(u32::try_from(id).map_err(|_| bad())?)?;
            next = id + 1;
        }
    }
    if body.is_empty() {
        Ok(())
    } else {
        Err(bad())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_read_back_and_damaged_ones_are_refused() {
        for (columns, step, count) in [
            (1000, 1, 1000),
            (60_000, 3, 5000),
            (60_000, 977, 60),
            (70_000, 14_000, 5),
            (u32::MAX, 1 << 30, 4),
            (u32::MAX, 65_537, 65),
        ] {
            for gaps in [false, true] {
                let mut ids: Vec<_> =
                    (0..count).map(|nth| step * nth + nth % step.min(9)).collect();
                ids.dedup();
                let read = |list: &[u8]| {
                    let mut ids = Vec::new();
                    read_list(list, columns, |id| {
                        ids.push(id);
                        Ok(())
                    })
                    .map(|()| ids)
                };
                let mut list = Vec::new();
                put_list(&mut list, &mut ids, columns, gaps);
                assert_eq!(read(&list).unwrap(), ids);
                // Cut anywhere, it is never a shorter list by mistake.
                let len = id_width(columns);
                for cut in 1..list.len() {
                    let whole = list[0] == LIST_PLAIN && cut > 1 && (cut - 1) % len == 0;
                    assert_eq!(read(&list[..cut]).is_ok(), whole, "{columns} {gaps} {cut}");
                }
                assert!(read(&[list[0]]).is_err() && read(&[3, 0]).is_err());
            }
        }
        assert!(read_list(&[LIST_GAPS, 1, 0, 0, 0, 33, 0, 0, 0, 0, 0], 9, |_| Ok(())).is_err());
    }
}
