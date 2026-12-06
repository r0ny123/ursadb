//! Stage-2 index segment, format v1.
//!
//! A segment is one immutable file that maps grams to the files containing
//! them. File ids are dense, `0..file_count`, and local to the segment. All
//! integers are little-endian.
//!
//! ```text
//! header
//!     0  magic "URS2SEG\0"
//!     8  major version, u16 (1)
//!    10  section count, u16
//!    12  capability bits, u32 (CAP_*)
//!    16  file count, u64
//!    24  file length, u64
//!    32  section table, one entry per section, ascending by id:
//!            id u32, crc32c u32, offset u64, length u64
//!     .  reserved, u32 (0)
//!     .  crc32c of the header up to here, u32
//! postings    one list per gram, ascending by gram  (ids 0, 2, 4: g4, w4, g3)
//! directory   gram -> offset of its list            (ids 1, 3, 5: g4, w4, g3)
//! file ids    catalog id u64 + sha256 per file      (id 7)
//! sizes       u64 per file                          (id 6, CAP_SIZE)
//! trailer     magic again
//! ```
//!
//! Sections follow the header back to back, in any order, and fill the file
//! up to the trailer. A section exists if and only if its capability bit is
//! set; the file ids always exist.
//!
//! Compatibility. Readers refuse any other major version. The low 16
//! capability bits are required: a reader refuses a segment with one it does
//! not know, because skipping an index it cannot read could return fewer
//! files than it should. The high 16 bits are optional: they mark additions
//! that do not change what the known sections mean, and unknown ones are
//! ignored, as are sections with unknown ids. So v1 can grow new sections
//! without a new major version.
//!
//! Posting lists are described in `codec.rs`. A directory finds a list in
//! three steps, splitting the gram into 10 + 10 + 12 bits:
//!
//! * the last 8 bytes of the section hold the offset of the root node;
//! * the root node maps the top 10 bits to a mid node, which maps the next
//!   10 bits to a block. A node is a 1024-bit bitmap (16 u64 words) followed
//!   by one u64 offset per set bit, in bit order;
//! * a block covers 4096 consecutive grams and lists the ones present, by
//!   their low 12 bits, with the offset of each one's posting list: posting
//!   base u64, gram count u16, gram coding u8, offset low width u8, offset
//!   high-vector byte count u16; then the grams, as a 4096-bit bitmap
//!   (coding 1) or Elias-Fano coded over 0..4096 (coding 0), whichever is
//!   smaller; then the Elias-Fano coded offsets relative to the base.
//!
//! Node and block offsets are relative to the directory section, posting
//! offsets to the postings section. Blocks and nodes are written as soon as
//! they are complete, so a writer holds one of each plus the root.

mod codec;
pub mod grams;

mod build;
pub mod query;
mod reader;
mod writer;

pub use build::Builder;
pub use codec::Postings;
pub use query::{select, Query, SelectResult, SizeOp};
pub use reader::{Cursor, Section, Segment};
pub use writer::{FileEntry, SegmentWriter};

pub const MAGIC: [u8; 8] = *b"URS2SEG\0";
pub const VERSION: u16 = 1;

pub const CAP_G4: u32 = 1;
pub const CAP_W4: u32 = 2;
pub const CAP_G3: u32 = 4;
pub const CAP_SIZE: u32 = 8;
pub const CAP_ALL: u32 = CAP_G4 | CAP_W4 | CAP_G3 | CAP_SIZE;

/// Capability bits a reader must know to open a segment; the rest are optional.
pub const CAP_REQUIRED_MASK: u32 = 0xffff;

/// Builders that split the key space do it with [`Kind::partition`].
pub const PARTITION_BITS: u32 = 12;

pub(crate) const SECTION_TABLE_AT: usize = 32;
pub(crate) const SECTION_ENTRY_LEN: usize = 24;

pub(crate) fn header_len(sections: usize) -> usize {
    SECTION_TABLE_AT + SECTION_ENTRY_LEN * sections + 8
}

pub(crate) const SECTION_SIZES: usize = 6;
pub(crate) const SECTION_FILE_IDS: usize = 7;
pub(crate) const FILE_ID_LEN: usize = 40;
pub(crate) const NODE_BITMAP_LEN: usize = 128;
pub(crate) const BLOCK_BITS: u32 = 12;
pub(crate) const BLOCK_GRAMS: usize = 1 << BLOCK_BITS;
pub(crate) const BLOCK_HEADER_LEN: usize = 14;

pub const SECTION_NAMES: [&str; 8] = [
    "g4 postings",
    "g4 directory",
    "w4 postings",
    "w4 directory",
    "g3 postings",
    "g3 directory",
    "sizes",
    "file ids",
];

/// The gram kinds a segment can index; see [`grams`] for what each one means.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    G4,
    W4,
    G3,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::G4, Kind::W4, Kind::G3];

    pub fn cap(self) -> u32 {
        1 << self as u32
    }

    pub fn name(self) -> &'static str {
        ["g4", "w4", "g3"][self as usize]
    }

    /// Width of this kind's keys: g3 grams are 24-bit numbers.
    pub fn key_bits(self) -> u32 {
        [32, 32, 24][self as usize]
    }

    /// The partition of `gram`, out of `1 << PARTITION_BITS`: the top bits of
    /// its key. Partitions are per kind and ordered like the keys, so a
    /// kind's partitions written one after another are in gram order.
    pub fn partition(self, gram: u32) -> u32 {
        gram >> (self.key_bits() - PARTITION_BITS)
    }

    pub(crate) fn postings_section(self) -> usize {
        2 * self as usize
    }

    pub(crate) fn directory_section(self) -> usize {
        2 * self as usize + 1
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("not a stage-2 segment")]
    BadMagic,
    #[error("unsupported segment version {0}")]
    UnsupportedVersion(u16),
    #[error("unknown capability bits {0:#x}")]
    UnknownCapabilities(u32),
    #[error("segment has no {0} data")]
    MissingCapability(&'static str),
    #[error("checksum mismatch in {0}")]
    Checksum(&'static str),
    #[error("truncated segment")]
    Truncated,
    #[error("corrupt segment: {0}")]
    Corrupt(&'static str),
    #[error("invalid input: {0}")]
    Invalid(&'static str),
    #[error("invalid query: {0}")]
    Query(String),
}

pub type Result<T> = std::result::Result<T, Error>;
