//! Memory-mapped segment reader.

use crate::codec::{bitmap_rank, read_low, select, set_bits, Ef, Postings};
use crate::{
    Error, Kind, Result, BLOCK_BITS, BLOCK_GRAMS, BLOCK_HEADER_LEN, CAP_ALL, CAP_SIZE, FILE_ID_LEN,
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
    match bitmap_rank(slice(dir, node, NODE_BITMAP_LEN)?, slot) {
        Some(rank) => offset_at(dir, node + NODE_BITMAP_LEN + 8 * rank).map(Some),
        None => Ok(None),
    }
}

/// A parsed directory block.
struct Block<'a> {
    base: u64,
    count: usize,
    /// The grams' low 12 bits: a bitmap if `bitmap`, Elias-Fano otherwise.
    slots: &'a [u8],
    bitmap: bool,
    width: usize,
    offsets: &'a [u8],
}

impl<'a> Block<'a> {
    fn parse(dir: &'a [u8], at: usize) -> Result<Self> {
        let header = slice(dir, at, BLOCK_HEADER_LEN)?;
        let base = u64::from_le_bytes(header[..8].try_into().unwrap());
        let count = u16::from_le_bytes(header[8..10].try_into().unwrap()) as usize;
        let (bitmap, width) = (header[10] != 0, header[11] as usize);
        let high_len = u16::from_le_bytes(header[12..14].try_into().unwrap()) as usize;
        if !(1..=BLOCK_GRAMS).contains(&count) || header[10] > 1 || width > 56 {
            return Err(Error::Corrupt("directory block shape"));
        }
        let slots_len =
            if bitmap { BLOCK_GRAMS / 8 } else { Ef::new(count, BLOCK_GRAMS as u64).byte_len() };
        let slots = slice(dir, at + BLOCK_HEADER_LEN, slots_len)?;
        let offsets_len = (count * width).div_ceil(8) + high_len;
        let offsets = slice(dir, at + BLOCK_HEADER_LEN + slots_len, offsets_len)?;
        Ok(Self { base, count, slots, bitmap, width, offsets })
    }

    /// The index of `slot` among the block's grams, if it has that gram.
    fn rank(&self, slot: usize) -> Option<usize> {
        match self.bitmap {
            true => bitmap_rank(self.slots, slot).filter(|&rank| rank < self.count),
            false => Ef::new(self.count, BLOCK_GRAMS as u64).position(
                self.slots,
                self.count,
                slot as u64,
            ),
        }
    }

    fn slots(&self, out: &mut Vec<u16>) {
        match self.bitmap {
            true => out.extend(set_bits(self.slots).map(|slot| slot as u16)),
            false => out.extend(
                Ef::new(self.count, BLOCK_GRAMS as u64)
                    .values(self.slots, self.count)
                    .map(|slot| slot as u16),
            ),
        }
    }

    /// The posting offset of the block's `rank`-th gram.
    fn offset(&self, rank: usize) -> Result<u64> {
        let (low, high) = self.offsets.split_at((self.count * self.width).div_ceil(8));
        let bit = select(high, rank).ok_or(Error::Corrupt("directory block shape"))?;
        let offset = ((bit - rank) as u64) << self.width | read_low(low, rank, self.width);
        self.base.checked_add(offset).ok_or(Error::Corrupt("posting offset overflow"))
    }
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

    /// The size of the segment file.
    pub fn byte_len(&self) -> usize {
        self.map.len()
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
        let block = Block::parse(dir, block)?;
        let Some(rank) = block.rank(gram as usize % BLOCK_GRAMS) else {
            return Ok(None);
        };
        let offset = block.offset(rank)?;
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
                Block::parse(self.dir, at)?.slots(&mut self.slots);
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
