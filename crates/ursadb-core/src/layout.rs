//! The segment's bytes: which row a value belongs to, the header, and the
//! coding of sorted rows. See the crate documentation for the whole picture.

use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::ops::Range;

pub(crate) const PAGE: usize = 4096;
pub(crate) const PAGE_U64: u64 = PAGE as u64;

/// Rows are split by the top 12 bits of their numbers into the units of work
/// of a builder.
pub(crate) const PARTITIONS: usize = 4096;
/// A partition's share of the 24-bit row numbers.
pub(crate) const PARTITION_ROWS: usize = 4096;
/// The directory goes by this many rows.
pub(crate) const GROUP_ROWS: usize = 64;
/// Directory entry of a group: where its short rows are in the file, u64, the
/// number of long rows before it, u32, and a byte per row, [`size_byte`].
pub(crate) const GROUP_LEN: usize = 12 + GROUP_ROWS;
/// A row of this many entries and more is long: it has a record, [`Row::encode`].
pub(crate) const LONG_ENTRIES: u64 = 128;
pub(crate) const LONG_LEN: usize = 16;
/// Row bits of a large segment, and of one with at most `SMALL_ENTRIES`
/// entries, for which a directory of 2^24 rows would be most of its size.
pub(crate) const LARGE_ROW_BITS: u32 = 24;
pub(crate) const SMALL_ROW_BITS: u32 = 18;
const SMALL_ENTRIES: u64 = if cfg!(test) { 100_000 } else { 16 << 20 };

/// A tile has a bit for each three-byte value.
pub(crate) const TILE_WORDS: usize = 1 << (LARGE_ROW_BITS - 5);
/// How much of a packed file one tile covers. A tile also holds what starts
/// in the next `OVERLAP` bytes, so that no literal falls between two.
pub(crate) const TILE: usize = 8 << 20;
/// Literals are looked for in tiles this many bytes at a time at most.
pub(crate) const OVERLAP: usize = 256;

/// Multiplying by an odd number permutes the 32-bit values, and any low bits
/// of the product depend on as many low bits of the value only.
pub(crate) const MULTIPLIER: u32 = 0x9e37_79b9;
const INVERSE: u32 = 0x144c_bc89;
const _: () = assert!(MULTIPLIER.wrapping_mul(INVERSE) == 1);
/// The first and the last character of text.
pub(crate) const TEXT: [u8; 2] = *b" ~";

/// The number of the row for three bytes: the low 24 bits of their product,
/// turned by one byte. The top byte of those comes last, and it is the only
/// one that depends on the third of the three bytes. So the 256 rows
/// with the same first two are neighbours.
#[inline(always)]
pub(crate) fn row_of([a, b, c]: [u8; 3]) -> u32 {
    let product = u32::from_le_bytes([a, b, c, 0]).wrapping_mul(MULTIPLIER);
    (product & 0xffff) << 8 | product >> 16 & 0xff
}

/// The three bytes of a row.
#[inline(always)]
pub(crate) fn bytes_of(row: u32) -> [u8; 3] {
    let product = row >> 8 | row << 16;
    let [a, b, c, _] = product.wrapping_mul(INVERSE).to_le_bytes();
    [a, b, c]
}

/// Whether packed files store what belongs in the row for these three bytes,
/// as all others do: if they are text, or the first or the last is zero.
/// Random bytes seldom are like that, and literals often.
#[inline(always)]
pub(crate) fn is_common([a, b, c]: [u8; 3]) -> bool {
    let is_text = |byte: u8| byte.wrapping_sub(TEXT[0]) <= TEXT[1] - TEXT[0];
    (is_text(a) & is_text(b) & is_text(c)) | (a == 0) | (c == 0)
}

/// Which of the bytes just before and after a row's three belong in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sides {
    pub before: bool,
    pub after: bool,
}

impl Sides {
    /// Four bytes belong to the row around the lower one of the two in the
    /// middle, the first one if they are equal. 0 counts as the highest.
    pub fn of([a, centre, b]: [u8; 3]) -> Self {
        let rank = |byte: u8| byte.wrapping_sub(1);
        Self { before: rank(centre) < rank(a), after: rank(centre) <= rank(b) }
    }

    pub fn count(self) -> usize {
        usize::from(self.before) + usize::from(self.after)
    }
}

/// How many bytes of a value the entries of each row of a group have. In a
/// small segment, where a row stands for 64, those are both sides and the low
/// bits of the number.
#[inline]
pub(crate) fn value_lens(row_bits: u32, group: usize) -> [u8; GROUP_ROWS] {
    if row_bits == SMALL_ROW_BITS {
        return [SMALL_VALUE as u8; GROUP_ROWS];
    }
    // From one row to the next only the third byte changes, by the same.
    let [before, centre, after] = bytes_of((group * GROUP_ROWS) as u32);
    let after = |nth: u8| after.wrapping_add(nth.wrapping_mul(INVERSE as u8));
    std::array::from_fn(|nth| Sides::of([before, centre, after(nth as u8)]).count() as u8)
}
pub(crate) const SMALL_VALUE: usize = 3;

pub(crate) fn row_bits_for(entries: u64) -> u32 {
    if entries <= SMALL_ENTRIES {
        SMALL_ROW_BITS
    } else {
        LARGE_ROW_BITS
    }
}

/// The bytes of a file id in an entry.
pub(crate) fn id_width(columns: u32) -> usize {
    match columns {
        0..=0x1_0000 => 2,
        0x1_0001..=0x100_0000 => 3,
        _ => 4,
    }
}

/// The value and the id of an entry that starts with these bytes, for values
/// of one or two. The first is the top one of the value.
#[inline(always)]
pub(crate) fn split_entry(bytes: u64, value_len: usize, id_width: usize) -> (u64, u32) {
    let value = bytes & 0xff;
    let value = if value_len == 2 { value << 8 | bytes >> 8 & 0xff } else { value };
    (value, (bytes >> (8 * value_len) & ((1 << (8 * id_width)) - 1)) as u32)
}

/// The bits of a file id in a sorted row.
pub(crate) fn id_bits(columns: u32) -> u32 {
    u32::BITS - columns.saturating_sub(1).leading_zeros()
}

/// The directory's byte for a row: the number of its entries if it is short,
/// and otherwise 128 and up for about that many, in four steps from each
/// power of two to the next.
pub(crate) fn size_byte(entries: u64) -> u8 {
    if entries < LONG_ENTRIES {
        return entries as u8;
    }
    let power = entries.ilog2();
    let steps = u64::from(4 * (power - 7)) + (entries >> (power - 2) & 3);
    128 + steps.min(127) as u8
}

/// About how many entries a row with this byte has.
pub(crate) fn entries_about(byte: u8) -> u64 {
    match byte {
        0..128 => u64::from(byte),
        _ => u64::from(4 + byte % 4) << ((byte - 128) / 4 + 5),
    }
}

pub(crate) fn is_long(size_byte: u8) -> bool {
    u64::from(size_byte) >= LONG_ENTRIES
}

/// Where a row is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub offset: u64,
    pub len: u64,
    pub count: u64,
    /// Whether it is written by [`SortedRow`]; otherwise it has entries one
    /// after another.
    pub sorted: bool,
}

impl Row {
    /// The record of a long row: 47 bits, one, and twice 40.
    pub fn encode(&self) -> Result<[u8; LONG_LEN]> {
        if self.offset >> 47 != 0 || (self.len | self.count) >> 40 != 0 {
            return Err(Error::Invalid("a row is too long for one segment"));
        }
        let low = self.offset | u64::from(self.sorted) << 47;
        Ok((u128::from(low) | u128::from(self.len) << 48 | u128::from(self.count) << 88)
            .to_le_bytes())
    }

    pub fn decode(record: &[u8; LONG_LEN]) -> Self {
        let bits = u128::from_le_bytes(*record);
        let field = |from: u32, len: u32| (bits >> from) as u64 & ((1 << len) - 1);
        let (offset, sorted) = (field(0, 47), field(47, 1) != 0);
        Self { offset, len: field(48, 40), count: field(88, 40), sorted }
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
    Directory,
    Long,
    Tiles,
    TileFiles,
    Sizes,
    CatalogIds,
    Units,
    PageSums,
    SumSums,
}

pub(crate) const SECTIONS: usize = 10;
pub const SECTION_NAMES: [&str; SECTIONS] = [
    "rows",
    "directory",
    "long rows",
    "tiles",
    "tile files",
    "sizes",
    "catalog ids",
    "units",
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
        self.section(Section::Directory).offset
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
        let numbers = numbers.into_iter().chain([OVERLAP as u32, MULTIPLIER, 0, 0]);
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
        let expected = [
            (Section::Directory, (GROUP_LEN as u64) << self.row_bits >> GROUP_ROWS.ilog2()),
            (Section::Tiles, (tile_row_len(self.tiles) as u64) << LARGE_ROW_BITS),
            (Section::TileFiles, 4 * tiles),
            (Section::Sizes, 8 * files),
            (Section::CatalogIds, 8 * files),
            (Section::PageSums, 4 * (self.section(Section::PageSums).offset / PAGE_U64)),
            (Section::SumSums, 4 * self.section(Section::PageSums).len.div_ceil(PAGE_U64)),
        ];
        let ordered = [Section::Directory, Section::PageSums, Section::SumSums]
            .map(|section| self.section(section).offset);
        if expected.iter().any(|&(section, len)| self.section(section).len != len)
            || !self.section(Section::Long).len.is_multiple_of(LONG_LEN as u64)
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

/// A sorted row is a list of ascending numbers, coded this many at a time.
pub(crate) const BLOCK: usize = 64;
/// For every so many numbers but the first there is a head, behind the
/// blocks: the least the next number can be, and where its block starts.
const HEAD: u64 = 8 * BLOCK as u64;
const HEAD_LEN: usize = 12;

fn u48(bytes: &[u8]) -> u64 {
    le64(&[bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], 0, 0])
}

/// Writes a sorted row.
///
/// A number is written as how many are left out between it and the start of
/// its block, in two parts. Of the high bits there are only a few, and they
/// are nearly the same for all: the bit at their sum with the number's place in
/// the block is set in a bitmap of twice as many bits as the block has
/// numbers. The low bits, as few as that allows, follow one after another.
/// Where numbers are dense there are none, and the bitmap says which are
/// there.
pub(crate) struct SortedRow<'a> {
    out: &'a mut [u8],
    len: usize,
    count: u64,
    /// The least the next number can be.
    next: u64,
    /// Numbers that do not fill a block yet.
    waiting: Vec<u64>,
    heads: Vec<u8>,
}

impl<'a> SortedRow<'a> {
    /// The most bytes that so many numbers of so many bits take: of the low
    /// ones one more than if the numbers were spread evenly, a little more
    /// than two in the bitmap and the heads, and something for the last block.
    pub fn room(numbers: usize, bits: u32) -> usize {
        let low = bits.saturating_sub(numbers.checked_ilog2().unwrap_or(0));
        numbers * (4 + low as usize) / 8 + 8 * BLOCK
    }

    /// A row at the start of `out`.
    pub fn new(out: &'a mut [u8]) -> Self {
        Self { out, len: 0, count: 0, next: 0, waiting: Vec::new(), heads: Vec::new() }
    }

    /// Adds numbers in order, all larger than those before them.
    pub fn put(&mut self, numbers: &[u64]) {
        let mut waiting = std::mem::take(&mut self.waiting);
        let numbers = match waiting.is_empty() {
            true => numbers,
            false => {
                waiting.extend(numbers);
                &waiting
            }
        };
        let (blocks, rest) = numbers.as_chunks::<BLOCK>();
        blocks.iter().for_each(|block| self.block(block));
        self.waiting = rest.to_vec();
    }

    #[inline(always)]
    fn block(&mut self, numbers: &[u64]) {
        if self.count > 0 && self.count.is_multiple_of(HEAD) {
            self.heads.extend(&self.next.to_le_bytes()[..6]);
            self.heads.extend(&(self.len as u64).to_le_bytes()[..6]);
        }
        let count = numbers.len();
        let mut left_out = [0; BLOCK];
        for (nth, (left_out, number)) in left_out.iter_mut().zip(numbers).enumerate() {
            *left_out = number - self.next - nth as u64;
        }
        let most = left_out[count - 1];
        let low = most.checked_ilog2().unwrap_or(0).saturating_sub(count.ilog2());
        let low = low + u32::from(most >> low > count as u64);
        // Both words stay in registers this way.
        let mut bitmap = [0u64; 2];
        for (nth, left_out) in left_out[..count].iter().enumerate() {
            let bit = (left_out >> low) + nth as u64;
            let (one, second) = (1 << (bit % 64), 0u64.wrapping_sub(bit / 64 % 2));
            bitmap[0] |= one & !second;
            bitmap[1] |= one & second;
        }
        // More may be written than there is: the next bytes go over it.
        let (out, mut at) = (&mut self.out[self.len..], 1 + count.div_ceil(4));
        out[0] = low as u8;
        out[1..9].copy_from_slice(&bitmap[0].to_le_bytes());
        out[9..17].copy_from_slice(&bitmap[1].to_le_bytes());
        let (mut word, mut filled) = (0, 0);
        for left_out in &left_out[..count] {
            let bits = left_out & ((1 << low) - 1);
            word |= bits << filled;
            filled += low;
            if filled >= 64 {
                out[at..at + 8].copy_from_slice(&word.to_le_bytes());
                at += 8;
                filled -= 64;
                word = bits >> (low - filled);
            }
        }
        out[at..at + 8].copy_from_slice(&word.to_le_bytes());
        self.len += at + filled.div_ceil(8) as usize;
        self.next = numbers[count - 1] + 1;
        self.count += count as u64;
    }

    /// Writes what is missing, and tells where the row is if `out` starts at
    /// this offset.
    pub fn finish(mut self, offset: usize) -> Row {
        let last = std::mem::take(&mut self.waiting);
        if !last.is_empty() {
            self.block(&last);
        }
        self.out[self.len..][..self.heads.len()].copy_from_slice(&self.heads);
        let len = (self.len + self.heads.len()) as u64;
        Row { offset: offset as u64, len, count: self.count, sorted: true }
    }
}

pub(crate) const BAD_ROW: Error = Error::Corrupt("sorted row");

/// Reads a sorted row from front to back.
pub(crate) struct Numbers<'a, R> {
    /// Gives the bytes in a range of the row.
    read: R,
    count: u64,
    /// The length of all blocks, which the heads are behind.
    blocks: u64,
    heads: u64,
    /// How many heads are before the next number, and what is left of the
    /// blocks up to the next head, and of their numbers.
    head: u64,
    bytes: &'a [u8],
    left: u64,
    /// The least the next number can be, and the one behind the next head.
    next: u64,
    beyond: u64,
}

impl<'a, R: FnMut(Range<u64>) -> Result<&'a [u8]>> Numbers<'a, R> {
    /// Of a row of `len` bytes and `count` numbers.
    pub fn new(len: u64, count: u64, read: R) -> Result<Self> {
        let heads = count.saturating_sub(1) / HEAD;
        let blocks = len.checked_sub(heads * HEAD_LEN as u64).ok_or(BAD_ROW)?;
        let (head, bytes, left) = (0, &[][..], 0);
        // Whatever is wanted first is beyond what was read, which is nothing.
        Ok(Self { read, count, blocks, heads, head, bytes, left, next: 0, beyond: 0 })
    }

    /// The heads behind the first `range.start` ones up to `range.end`.
    fn heads(&mut self, range: Range<u64>) -> Result<&'a [[u8; HEAD_LEN]]> {
        let at = |heads: u64| self.blocks + heads * HEAD_LEN as u64;
        Ok((self.read)(at(range.start)..at(range.end))?.as_chunks().0)
    }

    /// Goes to the blocks that have so many heads before them.
    fn open(&mut self, head: u64) -> Result<()> {
        let mut start = |head: u64| match head.checked_sub(1) {
            None => Ok((0, 0)),
            Some(_) if head > self.heads => Ok((u64::MAX, self.blocks)),
            Some(at) => self.heads(at..head).map(|heads| (u48(&heads[0]), u48(&heads[0][6..]))),
        };
        let ((next, from), (beyond, to)) = (start(head)?, start(head + 1)?);
        if from > to || to > self.blocks {
            return Err(BAD_ROW);
        }
        self.bytes = (self.read)(from..to)?;
        self.left = HEAD.min(self.count - head * HEAD);
        (self.head, self.next, self.beyond) = (head, next, beyond);
        Ok(())
    }

    /// Goes to the last blocks whose head is not behind this number.
    fn seek(&mut self, number: u64) -> Result<()> {
        // The last page of heads is read at once.
        let is_before = |head: &[u8; HEAD_LEN]| u48(head) <= number;
        let (mut from, mut to) = (self.head, self.heads);
        while (to - from) * HEAD_LEN as u64 > PAGE_U64 {
            let middle = (from + to) / 2;
            match is_before(&self.heads(middle..middle + 1)?[0]) {
                true => from = middle + 1,
                false => to = middle,
            }
        }
        let before = self.heads(from..to)?.partition_point(is_before);
        self.open(from + before as u64)
    }

    /// Calls `each` for the numbers in a range that does not start before the
    /// end of one asked for earlier: with a number and a bit for it and each of
    /// the 63 after that is there.
    pub fn find(&mut self, wanted: Range<u64>, mut each: impl FnMut(u64, u64)) -> Result<()> {
        if wanted.start >= self.beyond {
            self.seek(wanted.start)?;
        }
        loop {
            while self.left > 0 {
                if self.next >= wanted.end || !self.block(&wanted, &mut each)? {
                    return Ok(());
                }
            }
            if !self.bytes.is_empty() {
                return Err(BAD_ROW);
            }
            if self.head == self.heads {
                return Ok(());
            }
            self.open(self.head + 1)?;
        }
    }

    /// Does that for the numbers of the next block. If none behind it can be
    /// wanted this returns false and stays there: others of it may be, later.
    #[inline(always)]
    fn block(&mut self, wanted: &Range<u64>, each: &mut impl FnMut(u64, u64)) -> Result<bool> {
        let (next, count) = (self.next, self.left.min(BLOCK as u64) as usize);
        let (&low, rest) = self.bytes.split_first().filter(|(&low, _)| low <= 48).ok_or(BAD_ROW)?;
        let (bitmap, rest) = rest.split_at_checked(count.div_ceil(4)).ok_or(BAD_ROW)?;
        let low_bytes = (count * usize::from(low)).div_ceil(8);
        // Eight bytes are read from any of them.
        let mut padded;
        let lows = match rest.get(..low_bytes + 8) {
            Some(lows) => lows,
            None => {
                padded = [0; 8 * 48 + 8];
                padded[..low_bytes].copy_from_slice(rest.get(..low_bytes).ok_or(BAD_ROW)?);
                &padded[..]
            }
        };
        let mut bits = [0; 16];
        bits[..bitmap.len()].copy_from_slice(bitmap);
        let words = [le64(&bits), le64(&bits[8..])];
        let number = |nth: usize, bit: usize| {
            let at = nth * usize::from(low);
            let low_bits = le64(&lows[at / 8..]) >> (at % 8) & ((1 << low) - 1);
            next + (((bit - nth) as u64) << low | low_bits) + nth as u64
        };
        let highest = words[1].checked_ilog2().map(|bit| bit + 64).or(words[0].checked_ilog2());
        let highest = highest.map(|bit| bit as usize).filter(|bit| *bit >= count - 1);
        let last = number(count - 1, highest.ok_or(BAD_ROW)?);
        if last < wanted.start {
            // A block behind this one may have what is wanted.
        } else if low == 0 {
            for (first, bits) in [next, next + 64].into_iter().zip(words) {
                let before = wanted.start.saturating_sub(first);
                let bits = if before < 64 { bits >> before << before } else { 0 };
                let behind = 64 - wanted.end.saturating_sub(first).min(64);
                let bits = if behind < 64 { bits << behind >> behind } else { 0 };
                if bits != 0 {
                    each(first, bits);
                }
            }
        } else {
            // What the first wanted one leaves out tells how many zeros are
            // before its bit at least.
            let zeros = (wanted.start.saturating_sub(next + BLOCK as u64 - 1) >> low) as usize;
            let (mut skip, mut nth) = (zeros, 0);
            for (first, mut bits) in [0, 64].into_iter().zip(words) {
                if skip > 0 {
                    let mut others = !bits;
                    while skip > 1 && others != 0 {
                        (skip, others) = (skip - 1, others & (others - 1));
                    }
                    if others == 0 {
                        continue;
                    }
                    (skip, nth) = (0, first + others.trailing_zeros() as usize + 1 - zeros);
                    bits &= !(others ^ (others - 1));
                }
                while bits != 0 {
                    if nth >= count {
                        return Err(BAD_ROW);
                    }
                    let number = number(nth, first + bits.trailing_zeros() as usize);
                    if number >= wanted.end {
                        return Ok(false);
                    }
                    if number >= wanted.start {
                        each(number, 1);
                    }
                    (nth, bits) = (nth + 1, bits & (bits - 1));
                }
            }
            if nth != count {
                return Err(BAD_ROW);
            }
        }
        if last >= wanted.end {
            return Ok(false);
        }
        (self.bytes, self.next) = (&rest[low_bytes..], last + 1);
        self.left -= count as u64;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_four_bytes_belong_to_one_row() {
        for row in (0..1 << LARGE_ROW_BITS).step_by(997) {
            assert_eq!(row_of(bytes_of(row)), row);
            // Same first two bytes: neighbours.
            let [a, b, _] = bytes_of(row);
            assert_eq!(bytes_of(row / 256 * 256)[..2], [a, b]);
            let (group, nth) = (row as usize / GROUP_ROWS, row as usize % GROUP_ROWS);
            let sides = Sides::of(bytes_of(row)).count();
            assert_eq!(usize::from(value_lens(LARGE_ROW_BITS, group)[nth]), sides);
        }
        let bytes = [0, 1, 2, 0x41, 0x80, 0xfe, 0xff];
        for four in 0..7usize.pow(4) {
            let [w, x, y, z] = [343, 49, 7, 1].map(|place| bytes[four / place % 7]);
            assert!(Sides::of([w, x, y]).after != Sides::of([x, y, z]).before, "{w} {x} {y} {z}");
        }
    }

    #[test]
    fn a_size_byte_tells_the_size_of_a_row() {
        assert!((0..128).all(|entries| entries_about(size_byte(entries)) == entries));
        for entries in (128..5000).chain([1 << 20, 0xff_ffff, (1 << 39) - 1]) {
            let about = entries_about(size_byte(entries));
            assert!(about <= entries && 5 * about > 4 * entries, "{entries}: {about}");
        }
        assert_eq!(size_byte(1 << 40), 255);
        let long = Row { offset: (1 << 47) - 1, len: 5, count: (1 << 40) - 1, sorted: true };
        assert_eq!(Row::decode(&long.encode().unwrap()), long);
        assert!(Row { offset: 1 << 47, ..long }.encode().is_err());
        assert!(Row { len: 1 << 40, ..long }.encode().is_err());
    }

    /// Codes numbers and reads those in a range.
    fn check(numbers: &[u64]) {
        let bits = 64 - numbers.last().unwrap().leading_zeros();
        let mut out = vec![7; 3 + SortedRow::room(numbers.len(), bits)];
        let mut row = SortedRow::new(&mut out[3..]);
        let (some, others) = numbers.split_at(numbers.len() / 2);
        [some, others].iter().for_each(|numbers| row.put(numbers));
        let row = row.finish(3);
        out.truncate(3 + row.len as usize);
        let (len, count) = (out.len() as u64 - 3, numbers.len() as u64);
        assert_eq!(row, Row { offset: 3, len, count, sorted: true });
        let bytes = &out[3..];
        let read = |bytes: &[u8], mut wanted: Range<u64>| {
            let mut found = Vec::new();
            let (len, count) = (bytes.len() as u64, numbers.len() as u64);
            let part = |range: Range<u64>| {
                bytes.get(range.start as usize..range.end as usize).ok_or(Error::Truncated)
            };
            let mut each = |first, bits: u64| {
                found.extend((0..64).filter(|bit| bits >> bit & 1 != 0).map(|bit| first + bit));
            };
            let mut row = Numbers::new(len, count, part)?;
            // In parts, some of which end within a block.
            for at in &numbers[..numbers.len().min(3)] {
                if wanted.contains(at) {
                    row.find(wanted.start..*at, &mut each)?;
                    wanted.start = *at;
                }
            }
            row.find(wanted, &mut each).map(|()| found)
        };
        assert_eq!(read(bytes, 0..u64::MAX).unwrap(), numbers);
        // Between any two heads, and more.
        for nth in (0..numbers.len()).step_by((1 + numbers.len() / 50).min(HEAD as usize)) {
            let (from, last) = (numbers[nth], numbers[(nth + 3000).min(numbers.len() - 1)]);
            for (start, end) in [(from, from + 1), (from.saturating_sub(1), from), (from, last + 1)]
            {
                let there = &numbers[numbers.partition_point(|number| *number < start)..];
                let there = &there[..there.partition_point(|number| *number < end)];
                assert_eq!(read(bytes, start..end).unwrap(), there);
            }
        }
        // Cut anywhere, it is never a shorter row by mistake.
        for cut in (0..bytes.len()).step_by(1 + bytes.len() / 200) {
            assert!(read(&bytes[..cut], 0..u64::MAX).is_err(), "{cut} of {}", bytes.len());
        }
    }

    #[test]
    fn sorted_rows_read_back() {
        let mut state = 1u64;
        let mut random = move || {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            state >> 20
        };
        check(&[0]);
        check(&[(1 << 48) - 1]);
        check(&[0, (1 << 48) - 1]);
        check(&(0..5000).collect::<Vec<_>>());
        // More heads than a page has.
        check(&(0..200_000).map(|number| 9 * number).collect::<Vec<_>>());
        for count in [2, 63, 64, 65, 128, 511, 512, 513, 1500] {
            for bits in [0, 1, 2, 3, 7, 20, 36] {
                let mut next = 0;
                let mut numbers = Vec::new();
                for _ in 0..count {
                    // Dense and sparse stretches in one row.
                    let bits = if random() % 100 < 97 { bits } else { 36 };
                    next += 1 + (random() & ((1 << bits) - 1));
                    numbers.push(next);
                }
                check(&numbers);
            }
        }
    }

    #[test]
    fn a_block_with_more_ones_than_numbers_is_refused() {
        // 100 at the start and one at the end, for 64 numbers.
        let bitmap = (u128::MAX >> 28 | 1 << 127).to_le_bytes();
        for low in 1..=48 {
            let row = [&[low][..], &bitmap, &vec![0; 8 * usize::from(low)]].concat();
            for start in 0..=64u64 {
                let read = |range: Range<u64>| Ok(&row[range.start as usize..range.end as usize]);
                let mut numbers = Numbers::new(row.len() as u64, 64, read).unwrap();
                assert!(numbers.find(start << low..u64::MAX, |_, _| ()).is_err(), "{low} {start}");
            }
        }
    }
}
