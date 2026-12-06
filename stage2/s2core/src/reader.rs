//! Memory-mapped segment reader.

use crate::codec::{read_low, select, Postings};
use crate::{
    Error, Kind, Result, BLOCK_BITS, BLOCK_HEADER_LEN, CAP_ALL, CAP_SIZE, FILE_ID_LEN,
    HEADER_CRC_AT, HEADER_LEN, MAGIC, NODE_BITMAP_LEN, SECTION_FILE_IDS, SECTION_NAMES,
    SECTION_SIZES, SECTION_TABLE_AT, VERSION,
};
use memmap2::Mmap;
use std::fs::File;
use std::path::Path;

/// One section-table entry.
#[derive(Clone, Copy, Debug, Default)]
pub struct Section {
    pub offset: usize,
    pub len: usize,
    pub crc: u32,
}

/// An open segment. Lookups read the mapping directly and allocate nothing.
pub struct Segment {
    map: Mmap,
    caps: u32,
    files: u32,
    sections: [Section; 8],
}

fn slice(bytes: &[u8], offset: usize, len: usize) -> Result<&[u8]> {
    bytes
        .get(offset..)
        .and_then(|tail| tail.get(..len))
        .ok_or(Error::Corrupt("read outside section"))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(slice(bytes, offset, 8)?.try_into().unwrap()))
}

fn offset_at(bytes: &[u8], offset: usize) -> Result<usize> {
    usize::try_from(u64_at(bytes, offset)?).map_err(|_| Error::Corrupt("offset too large"))
}

/// The child in `slot` of the directory node at `node`, if any.
fn child(dir: &[u8], node: usize, slot: usize) -> Result<Option<usize>> {
    let bitmap = slice(dir, node, NODE_BITMAP_LEN)?;
    let word = |i: usize| u64::from_le_bytes(bitmap[8 * i..][..8].try_into().unwrap());
    let (present, bit) = (word(slot / 64), 1u64 << (slot % 64));
    if present & bit == 0 {
        return Ok(None);
    }
    let rank = (0..slot / 64).map(|i| word(i).count_ones()).sum::<u32>()
        + (present & (bit - 1)).count_ones();
    offset_at(dir, node + NODE_BITMAP_LEN + 8 * rank as usize).map(Some)
}

/// The non-empty bitmap words of the block at `block`, as (word index, word).
fn block_words(dir: &[u8], block: usize) -> Result<impl Iterator<Item = (usize, u64)> + '_> {
    let nonempty = u64_at(dir, block + 8)?;
    let words = slice(dir, block + BLOCK_HEADER_LEN, 8 * nonempty.count_ones() as usize)?;
    Ok((0..64)
        .filter(move |i| nonempty >> i & 1 != 0)
        .zip(words.chunks_exact(8))
        .map(|(i, word)| (i, u64::from_le_bytes(word.try_into().unwrap()))))
}

/// The posting offset stored for `slot` in the block at `block`, if any.
fn block_lookup(dir: &[u8], block: usize, slot: usize) -> Result<Option<u64>> {
    let mut rank = 0;
    let mut found = false;
    for (i, word) in block_words(dir, block)? {
        if i == slot / 64 {
            found = word >> (slot % 64) & 1 != 0;
            rank += (word & ((1 << (slot % 64)) - 1)).count_ones() as usize;
            break;
        }
        rank += word.count_ones() as usize;
    }
    if !found {
        return Ok(None);
    }
    let header = slice(dir, block, BLOCK_HEADER_LEN)?;
    let base = u64::from_le_bytes(header[..8].try_into().unwrap());
    let nonempty = u64::from_le_bytes(header[8..16].try_into().unwrap());
    let count = u16::from_le_bytes(header[16..18].try_into().unwrap()) as usize;
    let width = header[18] as usize;
    let high_len = u16::from_le_bytes(header[19..21].try_into().unwrap()) as usize;
    if rank >= count || width > 56 {
        return Err(Error::Corrupt("directory block shape"));
    }
    let low_at = block + BLOCK_HEADER_LEN + 8 * nonempty.count_ones() as usize;
    let low_len = (count * width).div_ceil(8);
    let low = read_low(slice(dir, low_at, low_len)?, rank, width);
    let high = select(slice(dir, low_at + low_len, high_len)?, rank)
        .ok_or(Error::Corrupt("directory block shape"))?;
    let offset = ((high - rank) as u64) << width | low;
    base.checked_add(offset).map(Some).ok_or(Error::Corrupt("posting offset overflow"))
}

impl Segment {
    /// Maps a segment and checks its header, section table and trailer.
    ///
    /// This is cheap and does not read the sections; [`verify`](Self::verify)
    /// does. The file must not change while it is open: published segments
    /// are immutable.
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let map = unsafe { Mmap::map(&file)? };
        if map.len() < MAGIC.len() {
            return Err(Error::Truncated);
        }
        if map[..8] != MAGIC {
            return Err(Error::BadMagic);
        }
        if map.len() < HEADER_LEN + MAGIC.len() {
            return Err(Error::Truncated);
        }
        let version = u16::from_le_bytes(map[8..10].try_into().unwrap());
        if version != VERSION {
            return Err(Error::UnsupportedVersion(version));
        }
        let crc = u32::from_le_bytes(map[HEADER_CRC_AT..][..4].try_into().unwrap());
        if crc != crc32c::crc32c(&map[..HEADER_CRC_AT]) {
            return Err(Error::Checksum("header"));
        }
        let caps = u32::from_le_bytes(map[12..16].try_into().unwrap());
        if caps & !CAP_ALL != 0 {
            return Err(Error::UnknownCapabilities(caps & !CAP_ALL));
        }
        let body_end = map.len() - MAGIC.len();
        if u64_at(&map, 24)? != map.len() as u64 || map[body_end..] != MAGIC {
            return Err(Error::Truncated);
        }
        let files =
            u32::try_from(u64_at(&map, 16)?).map_err(|_| Error::Corrupt("file count too large"))?;
        let mut sections = [Section::default(); 8];
        for (i, section) in sections.iter_mut().enumerate() {
            let entry = SECTION_TABLE_AT + 24 * i;
            section.offset = offset_at(&map, entry)?;
            section.len = offset_at(&map, entry + 8)?;
            section.crc = u32::from_le_bytes(map[entry + 16..][..4].try_into().unwrap());
            let end = section.offset.checked_add(section.len);
            if end.is_none_or(|end| end > body_end)
                || (section.len != 0 && section.offset < HEADER_LEN)
            {
                return Err(Error::Corrupt("section outside file"));
            }
        }
        let sizes = if caps & CAP_SIZE != 0 { 8 * files as usize } else { 0 };
        if sections[SECTION_SIZES].len != sizes
            || sections[SECTION_FILE_IDS].len != FILE_ID_LEN * files as usize
        {
            return Err(Error::Corrupt("file table length"));
        }
        Ok(Self { map, caps, files, sections })
    }

    /// Reads the whole segment: checks every section checksum, then walks
    /// every posting list of every directory.
    pub fn verify(&self) -> Result<()> {
        for (i, name) in SECTION_NAMES.iter().enumerate() {
            if crc32c::crc32c(self.section(i)) != self.sections[i].crc {
                return Err(Error::Checksum(name));
            }
        }
        let mut ids = Vec::new();
        for kind in Kind::ALL.into_iter().filter(|kind| self.caps & kind.cap() != 0) {
            let mut cursor = self.cursor(kind)?;
            while let Some((_, postings)) = cursor.next()? {
                postings.decode(&mut ids)?;
            }
        }
        Ok(())
    }

    pub fn capabilities(&self) -> u32 {
        self.caps
    }

    pub fn file_count(&self) -> u32 {
        self.files
    }

    pub fn sections(&self) -> &[Section; 8] {
        &self.sections
    }

    fn section(&self, index: usize) -> &[u8] {
        let section = self.sections[index];
        &self.map[section.offset..section.offset + section.len]
    }

    /// The size in bytes of file `id`.
    pub fn size(&self, id: u32) -> Result<u64> {
        if self.caps & CAP_SIZE == 0 {
            return Err(Error::MissingCapability("size"));
        }
        self.check_id(id)?;
        u64_at(self.section(SECTION_SIZES), 8 * id as usize)
    }

    /// The catalog id and sha256 of file `id`.
    pub fn file_id(&self, id: u32) -> Result<(u64, [u8; 32])> {
        self.check_id(id)?;
        let entry = slice(self.section(SECTION_FILE_IDS), FILE_ID_LEN * id as usize, FILE_ID_LEN)?;
        let catalog_id = u64::from_le_bytes(entry[..8].try_into().unwrap());
        Ok((catalog_id, entry[8..].try_into().unwrap()))
    }

    fn check_id(&self, id: u32) -> Result<()> {
        if id >= self.files {
            return Err(Error::Invalid("file id out of range"));
        }
        Ok(())
    }

    fn index(&self, kind: Kind) -> Result<(&[u8], &[u8])> {
        if self.caps & kind.cap() == 0 {
            return Err(Error::MissingCapability(kind.name()));
        }
        Ok((self.section(kind.directory_section()), self.section(kind.postings_section())))
    }

    /// The posting list of `gram`, or `None` if no file contains it.
    pub fn postings(&self, kind: Kind, gram: u32) -> Result<Option<Postings<'_>>> {
        let (dir, postings) = self.index(kind)?;
        let root = offset_at(dir, dir.len().wrapping_sub(8))?;
        let Some(mid) = child(dir, root, (gram >> 22) as usize)? else {
            return Ok(None);
        };
        let Some(block) = child(dir, mid, (gram >> BLOCK_BITS) as usize & 1023)? else {
            return Ok(None);
        };
        let Some(offset) = block_lookup(dir, block, gram as usize & ((1 << BLOCK_BITS) - 1))?
        else {
            return Ok(None);
        };
        let list = usize::try_from(offset).ok().and_then(|offset| postings.get(offset..));
        let list = list.ok_or(Error::Corrupt("posting offset outside section"))?;
        Ok(Some(Postings::parse(list, u64::from(self.files))?.0))
    }

    /// Walks every gram of `kind` with its posting list, in ascending gram order.
    pub fn cursor(&self, kind: Kind) -> Result<Cursor<'_>> {
        let (dir, postings) = self.index(kind)?;
        Ok(Cursor {
            dir,
            postings,
            universe: u64::from(self.files),
            root: offset_at(dir, dir.len().wrapping_sub(8))?,
            mid: 0,
            next_block: 0,
            base: 0,
            slots: Vec::new(),
            next_slot: 0,
            pos: 0,
        })
    }
}

/// Sequential reader over one gram kind; see [`Segment::cursor`].
pub struct Cursor<'a> {
    dir: &'a [u8],
    postings: &'a [u8],
    universe: u64,
    root: usize,
    /// Offset of the mid node that covers `next_block`.
    mid: usize,
    /// The next block to look at, as the gram's top 20 bits.
    next_block: usize,
    /// First gram of the loaded block, and the slots it has grams in.
    base: u32,
    slots: Vec<u16>,
    next_slot: usize,
    /// Offset of the next list in the postings section.
    pos: usize,
}

impl<'a> Cursor<'a> {
    /// Loads the next non-empty block; false when the directory is exhausted.
    fn load_block(&mut self) -> Result<bool> {
        loop {
            if self.next_block & 1023 == 0 {
                // At a mid node boundary: find the next mid node that exists.
                let mut found = false;
                for top in self.next_block >> 10..1024 {
                    if let Some(mid) = child(self.dir, self.root, top)? {
                        (self.mid, self.next_block, found) = (mid, top << 10, true);
                        break;
                    }
                }
                if !found {
                    return Ok(false);
                }
            }
            let block = self.next_block;
            self.next_block += 1;
            if let Some(at) = child(self.dir, self.mid, block % 1024)? {
                self.base = (block as u32) << BLOCK_BITS;
                self.slots.clear();
                for (i, mut word) in block_words(self.dir, at)? {
                    while word != 0 {
                        self.slots.push((64 * i) as u16 + word.trailing_zeros() as u16);
                        word &= word - 1;
                    }
                }
                self.next_slot = 0;
                return Ok(true);
            }
        }
    }

    #[allow(clippy::should_implement_trait)] // fallible, so not an Iterator
    pub fn next(&mut self) -> Result<Option<(u32, Postings<'a>)>> {
        while self.next_slot == self.slots.len() {
            if !self.load_block()? {
                return match self.pos == self.postings.len() {
                    true => Ok(None),
                    false => Err(Error::Corrupt("postings without directory entries")),
                };
            }
        }
        let gram = self.base | u32::from(self.slots[self.next_slot]);
        self.next_slot += 1;
        let (list, tag_len) = Postings::parse(&self.postings[self.pos..], self.universe)?;
        self.pos += tag_len + list.byte_len()?;
        Ok(Some((gram, list)))
    }
}
