//! An index segment: which files may contain given bytes.
//!
//! A segment is one immutable file. It has every four bytes that occur
//! anywhere in its files, exactly: a value is listed with a file if and only
//! if it is there. Files have dense ids, `0..file_count`, and all integers
//! are little-endian.
//!
//! # Rows
//!
//! A value is multiplied by an odd constant, which permutes the 32-bit
//! numbers. The low 24 bits of the product depend on the value's first three
//! bytes only: they are its **row**. The top 8 bits are its **suffix**. A
//! row is a list of entries, a suffix and a file each. So a row holds all
//! that starts with some three bytes, a literal of three bytes takes one
//! row, and one of four takes the entries in it with one suffix.
//!
//! Text in UTF-16LE has the value of four characters at once: eight bytes
//! that are four printable characters with zeros between are also stored as
//! those four with their high bits set, which plain text never has.
//!
//! The last three bytes of a file start no value. They are in a table of
//! **tails**, for literals of three bytes.
//!
//! A file whose content looks random, like packed or encrypted code, has
//! nearly as many values as bytes. Such a **packed** file has only one value
//! in eight in the rows. Instead, each 4 MiB of it (and 256 bytes more) are
//! a **tile**: a bit for each of the 2^24 rows, set if it has the row's
//! three bytes. The bits of all tiles for a row lie together.
//!
//! # Layout
//!
//! ```text
//! header            one page: see below
//! tiles             per row, a bit per tile
//! rows              back to back, in groups of 64 rows
//! row counts        the entries of each row, u8; 255 if they are more
//! row groups        per 64 rows: file offset u64, long rows before it u32
//! long rows         per row of 255 entries and more: their number u32,
//!                   the row's bytes u32 with bit 31 if sorted by suffix
//! tile files        the file of each tile, u32
//! sizes             per file u64
//! catalog ids       per file u64: what the outside calls it
//! sha256            per file
//! units             in chunked segments, see [`units`]
//! tails             row and column, u32 each, ascending
//! page checksums    CRC32C of each page before this section, u32
//! checksums of checksums   CRC32C of each page of the section before
//! ```
//!
//! An entry is the suffix, then the file id in as few bytes as the largest
//! needs, 2 to 4. A segment with few entries has only 2^18 rows, each for 64
//! of those above, and the low 6 bits of the row number in front of each
//! file id. In other segments, a row of 2048 entries and more is **sorted by
//! suffix**: 257 u32 offsets, then a list of file ids for each suffix, as
//! plain ids, gaps or a bitmap, whichever its first byte says.
//!
//! The header page has the magic, version, section count, capability bits
//! (`CAP_*`), file count and file length, then 24 bytes per section (id u32,
//! 0 u32, offset u64, length u64), then the constants above, a fingerprint of
//! what the segment was made from, and the **digest**: SHA-256 of the header
//! page without it and the checksums of checksums. The digest stands for
//! the whole file. A page is checked against its checksum when it is
//! first read, so damage is an error and never a file that is not found.
//!
//! A segment with `CAP_UNITS` is chunked: its rows and tails hold units in
//! place of files.
//!
//! A **fast copy** is a separate file with the header page and all from the
//! row counts on. Every lookup reads some of that, so it can sit on a faster
//! disk than the rows; see [`Segment::write_fast_copy`].

mod build;
mod cold;
mod input;
mod kernels;
mod layout;
mod merge;
mod output;
pub mod query;
mod reader;
mod scan;
mod set;
pub mod units;
mod workdir;

pub use build::{build, BuildOptions, BuildStats};
pub use input::{Form, Input};
pub use kernels::Kernels;
pub use layout::{Extent, Section, SECTION_NAMES};
pub use merge::compact;
pub use query::{select, select_count, Query, SelectResult};
pub use reader::{Segment, Units};
pub use units::Chunking;

pub const MAGIC: [u8; 8] = *b"URS2SEG\0";
pub const VERSION: u16 = 2;

/// Set in every segment: it answers for bytes, wide text, three-byte
/// literals and file sizes.
pub const CAP_ALL: u32 = 15;
/// The rows hold units, not files; see [`units`].
pub const CAP_UNITS: u32 = 32;
/// Some files are packed.
pub const CAP_PACKED: u32 = 128;

/// What a segment says about a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub catalog_id: u64,
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("not a segment")]
    BadMagic,
    #[error("unsupported segment version {0}")]
    UnsupportedVersion(u16),
    #[error("checksum mismatch in {0}")]
    Checksum(String),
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
