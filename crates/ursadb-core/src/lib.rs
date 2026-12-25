//! An index segment: which files may contain given bytes.
//!
//! A segment is one immutable file. It has every four bytes that occur
//! anywhere in its files, and lists all files that have them. It lists others
//! only in two cases explained below: four bytes that start or end with zeros,
//! and packed files. Files have dense ids, `0..file_count`, and all integers
//! are little-endian.
//!
//! # Rows
//!
//! Of four bytes next to each other the lower one of the two in the middle
//! is the **centre**, or the first if they are the same; 0 counts as the
//! highest. The centre and the bytes at both sides of it are the **row** of
//! the four, and the byte that is left is in an entry of that row, with the
//! file. So a file has at most one entry for each of its bytes, as a centre:
//! with the byte before the row's three if the centre is lower than the
//! first of them, and with the one after them if it is not higher than the
//! last. An entry has one of them or both, which is the same for all of a
//! row. A row that needs neither is empty.
//!
//! A literal of four bytes takes one look-up, and a longer one at most as
//! many as it has four bytes next to each other. One of three bytes is all of
//! a row, or if that is an empty one, the entries with its first byte in the
//! 256 rows that start with the other two. Two zeros seem to be in front of
//! every file and behind it, so that its ends have entries too. A literal that
//! starts or ends with zeros may therefore also be found where a file starts
//! or ends with the rest of it.
//!
//! In UTF-16LE text the characters are the centres, because the zeros between
//! them count as the highest. So an entry has three characters.
//!
//! A file whose content looks random, like packed or encrypted code, has
//! nearly as many entries as bytes. Such a **packed** file is only in the
//! **common** rows: those of three characters from space to `~`, and those
//! with a zero first or last. Random bytes are seldom in them, and literals
//! often. For all other rows, each 8 MiB of the file (and 256 bytes more) are
//! a **tile**: a bit for each three bytes there can be, set if it has them.
//! The bits of all tiles for the same three bytes lie together.
//!
//! The number of a row is its three bytes, multiplied by an odd constant and
//! turned by eight of the 24 bits. That spreads the rows, but those with the
//! same first two bytes are neighbours.
//!
//! # Layout
//!
//! ```text
//! header            one page: see below
//! tiles             per row number, a bit per tile
//! rows              the short ones of every 64 back to back, long ones where
//!                   their records say
//! directory         per 64 rows: file offset of the short ones u64, long rows
//!                   before them u32, and a byte per row: how many entries,
//!                   or 128 and more for about how many in a long one
//! long rows         per row of 128 entries and more, 16 bytes: file offset
//!                   (47 bits), if it is sorted (1), its bytes (40) and
//!                   entries (40)
//! tile files        the file of each tile, u32
//! sizes             per file u64
//! catalog ids       per file u64: what the outside calls it
//! units             in chunked segments, see [`units`]
//! page checksums    CRC32C of each page before this section, u32
//! checksums of checksums   CRC32C of each page of the section before
//! ```
//!
//! An entry is the byte before, the byte after, whichever its row needs, and
//! then the file id in as few bytes as the largest needs, 2 to 4. A segment
//! with few entries has only 2^18 rows, each for 64 of those above. Its
//! entries always have two bytes, the second one 0 if the row needs only one,
//! and behind them the low 6 bits of the row's number.
//!
//! In other segments a long row may be **sorted**. Then its entries are
//! ascending numbers: on top the byte before, below it the one after, and
//! below those as many bits as the largest file id needs. 64 at a time are a
//! block, which has of each number how many are left out before it since the
//! block could have started. The first byte of a block says how many of their
//! low bits follow one after another at its end. In front of those is a bitmap
//! of two bits per number, with the bit set at the sum of a number's high bits
//! and its place in the block. Behind the blocks there are heads, one for
//! every 512 numbers but the first: the smallest one that could follow, and
//! where in the row its block is, in 6 bytes each.
//!
//! The header page has the magic, version, section count, capability bits
//! (`CAP_*`), file count and file length, then 24 bytes per section (id u32,
//! 0 u32, offset u64, length u64), then the constants above, a fingerprint of
//! what the segment was made from, and the **digest**: SHA-256 of the header
//! page without it and the checksums of checksums. The digest stands for
//! the whole file. A page is checked against its checksum when it is
//! first read, so damage is an error and never a file that is not found.
//!
//! A segment with `CAP_UNITS` is chunked: its rows hold units in place of
//! files.
//!
//! A **fast copy** is a separate file with the header page and all from the
//! directory on. Every look-up reads some of that, so it can sit on a faster
//! disk than the rows; see [`Segment::write_fast_copy`].

#![warn(clippy::undocumented_unsafe_blocks)]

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
pub const VERSION: u16 = 3;

/// Set in every segment: it answers for literals of three bytes and more,
/// and for file sizes.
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

// Unit tests work with the files and queries of the others.
#[cfg(test)]
extern crate self as ursadb_core;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod common;
