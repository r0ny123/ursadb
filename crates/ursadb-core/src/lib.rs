//! Index segment, format v1.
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
//! slice       start, end and step, u16 each         (id 8, CAP_SLICE)
//! units       what the lists hold, if not files     (id 9, CAP_UNITS)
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
//! A segment with `CAP_SLICE` was built from only part of gram space, to
//! measure a large corpus on little disk; see [`Slice`]. It says nothing
//! about the grams it leaves out, so lookups of those grams are refused. The
//! bit is a required one, so a reader that does not know about slices
//! refuses the segment rather than take it for a full one.
//!
//! A segment with `CAP_UNITS` is chunked: its g4 and w4 posting lists hold
//! unit ids, `0..unit_count`, where a unit is a chunk of file content or the
//! seam between two chunks; see [`units`]. Its g3 lists hold file ids. The units section says which files
//! each unit is in: the window, the shortest, average and longest chunk
//! length, u32 each; the unit count, the bytes of all files and the bytes of
//! the distinct chunks, u64 each; then one u64 per unit and one more, where
//! its files start and end in the u32 file ids that follow, ascending per
//! unit. The bit is a required one: a reader that took unit ids for file
//! ids would return the wrong files.
//! With `CAP_UNIT_GROUPS`, pairs of u32 file and unit ends follow the file ids
//! in that section. Each pair ends one original segment's range, in order.
//! The last pair is implicit from the total counts. File ends increase
//! strictly, and unit ends may repeat where files have no units. Queries
//! use these ranges for the file-level posting-list shortcut.
//!
//! A segment with `CAP_PACKED` has packed files, which only some of their g4
//! grams list; see [`grams`]. The bit is a required one: a reader that asked
//! for all of a literal's grams would miss them.
//!
//! A fast copy is a separate file with the header and every section but the
//! posting lists, back to back in id order; see [`Segment::write_fast_copy`].
//! A lookup reads mostly those sections, so the copy can live on a faster
//! disk. It is used only while its header equals the segment's.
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
mod compact;
mod parallel;
pub mod query;
mod reader;
mod run;
pub mod units;
mod writer;

pub use build::Builder;
pub use codec::Postings;
pub use compact::{compact, compact_with_buffer, compact_with_workers};
pub use parallel::{build, BuildOptions, BuildStats};
pub use query::{select, select_count, Query, SelectResult};
pub use reader::{Cursor, Section, Segment, Units};
pub use units::{Chunking, UnitTable};
pub use writer::{FileEntry, SegmentWriter};

pub const MAGIC: [u8; 8] = *b"URS2SEG\0";
pub const VERSION: u16 = 1;

pub const CAP_G4: u32 = 1;
pub const CAP_W4: u32 = 2;
pub const CAP_G3: u32 = 4;
pub const CAP_SIZE: u32 = 8;
/// Everything a builder can be asked to index.
pub const CAP_ALL: u32 = CAP_G4 | CAP_W4 | CAP_G3 | CAP_SIZE;
/// Set by the writer when the segment holds only a [`Slice`] of gram space.
pub const CAP_SLICE: u32 = 16;
/// Set by the writer when the posting lists hold units, not files; see [`units`].
pub const CAP_UNITS: u32 = 32;
pub(crate) const CAP_UNIT_GROUPS: u32 = 64;
/// Set by the writer when a file is listed as packed; see [`grams`].
pub const CAP_PACKED: u32 = 128;

/// Capability bits a reader must know to open a segment; the rest are optional.
pub const CAP_REQUIRED_MASK: u32 = 0xffff;

/// Builders that split the key space do it with [`Kind::partition`].
pub const PARTITION_BITS: u32 = 12;
pub const PARTITIONS: usize = 1 << PARTITION_BITS;

pub(crate) const SECTION_TABLE_AT: usize = 32;
pub(crate) const SECTION_ENTRY_LEN: usize = 24;

pub(crate) fn header_len(sections: usize) -> usize {
    SECTION_TABLE_AT + SECTION_ENTRY_LEN * sections + 8
}

pub(crate) const SECTION_SIZES: usize = 6;
pub(crate) const SECTION_FILE_IDS: usize = 7;
pub(crate) const SECTION_SLICE: usize = 8;
pub(crate) const SECTION_UNITS: usize = 9;
pub(crate) const FILE_ID_LEN: usize = 40;
pub(crate) const NODE_BITMAP_LEN: usize = 128;
pub(crate) const BLOCK_BITS: u32 = 12;
pub(crate) const BLOCK_GRAMS: usize = 1 << BLOCK_BITS;
pub(crate) const BLOCK_HEADER_LEN: usize = 14;

/// Indexed by section id.
pub const SECTION_NAMES: [&str; 10] = [
    "g4 postings",
    "g4 directory",
    "w4 postings",
    "w4 directory",
    "g3 postings",
    "g3 directory",
    "sizes",
    "file ids",
    "slice",
    "units",
];
const _: () = assert!(SECTION_NAMES.len() == SECTION_UNITS + 1, "every section has a name");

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
    pub const fn key_bits(self) -> u32 {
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

    /// Whether the lists of this kind hold units in a chunked segment.
    pub(crate) fn lists_units(self) -> bool {
        self != Kind::G3
    }
}

/// The partitions a partial segment holds: `start`, `start + step`, ... below `end`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slice {
    start: u16,
    end: u16,
    step: u16,
}

impl Slice {
    /// `end` is cut back to just past the last partition taken, so equal
    /// slices are equal values. A slice of every partition is refused: that
    /// is a full segment.
    pub fn new(start: u16, end: u16, step: u16) -> Result<Self> {
        if start >= end || usize::from(end) > PARTITIONS || step == 0 {
            return Err(Error::Invalid("slice is empty or outside the partition space"));
        }
        let last = start + (end - 1 - start) / step * step;
        let step = if last == start { 1 } else { step };
        if (start, usize::from(last) + 1, step) == (0, PARTITIONS, 1) {
            return Err(Error::Invalid("a slice must leave some partitions out"));
        }
        Ok(Self { start, end: last + 1, step })
    }

    pub(crate) fn words(self) -> [u16; 3] {
        [self.start, self.end, self.step]
    }

    pub fn has_partition(self, partition: u32) -> bool {
        (u32::from(self.start)..u32::from(self.end)).contains(&partition)
            && (partition - u32::from(self.start)).is_multiple_of(u32::from(self.step))
    }

    /// Whether the segment indexes `gram`. If not, it cannot tell which files contain it.
    pub fn contains(self, kind: Kind, gram: u32) -> bool {
        self.has_partition(kind.partition(gram))
    }
}

/// Parses `START..END` or `START..END/STEP`.
impl std::str::FromStr for Slice {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let (range, step) = text.split_once('/').unwrap_or((text, "1"));
        let numbers = range.split_once("..").and_then(|(start, end)| {
            Some((start.parse().ok()?, end.parse().ok()?, step.parse().ok()?))
        });
        let (start, end, step) = numbers.ok_or(Error::Invalid("slice is not START..END[/STEP]"))?;
        Self::new(start, end, step)
    }
}

impl std::fmt::Display for Slice {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}..{}/{}", self.start, self.end, self.step)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("not a segment")]
    BadMagic,
    #[error("unsupported segment version {0}")]
    UnsupportedVersion(u16),
    #[error("unknown capability bits {0:#x}")]
    UnknownCapabilities(u32),
    #[error("gram is outside the slice this segment holds")]
    OutsideSlice,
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

/// How a build input keeps its content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The file's bytes as they are.
    Raw,
    /// A sample stored as checksummed zstd frames, which reads as the bytes
    /// they hold.
    Zstd,
    /// Such frames, `len` bytes of a pack file from `offset`.
    Pack { offset: u64, len: u64 },
}

/// How errors name an input: its path, and the range of a pack.
pub fn input_name(path: &std::path::Path, form: Form) -> String {
    match form {
        Form::Pack { offset, len } => format!("{}@{offset}+{len}", path.display()),
        _ => path.display().to_string(),
    }
}

/// Opens an input file to read its content, as `form` says it is kept.
pub fn open_input(path: &std::path::Path, form: Form) -> std::io::Result<Box<dyn std::io::Read>> {
    let file = std::fs::File::open(path)?;
    let (start, len) = match form {
        Form::Raw => return Ok(Box::new(file)),
        Form::Zstd => (0, file.metadata()?.len()),
        Form::Pack { offset, len } => (offset, len),
    };
    let window = Window { file, start, len, at: 0 };
    Ok(Box::new(Stored { frame: next_frame(window, 0)? }))
}

/// A stored sample, read a frame at a time. Every frame must carry a
/// checksum; a damaged, cut short or unchecked frame is an error, never a
/// shorter file.
struct Stored {
    frame: Option<zstd::Decoder<'static, std::io::BufReader<Window>>>,
}

/// `len` bytes of `file` from `start`, read with pread: a frame that runs
/// past the end is cut short.
struct Window {
    file: std::fs::File,
    start: u64,
    len: u64,
    at: u64,
}

impl std::io::Read for Window {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let want = buf.len().min(usize::try_from(self.len - self.at).unwrap_or(usize::MAX));
        let read = self.file.read_at(&mut buf[..want], self.start + self.at)?;
        self.at += read as u64;
        Ok(read)
    }
}

/// The frame at offset `at` of `window`, or None at the end of a window
/// that had one before.
fn next_frame(
    mut window: Window,
    at: u64,
) -> std::io::Result<Option<zstd::Decoder<'static, std::io::BufReader<Window>>>> {
    use std::io::{Error, ErrorKind, Read};
    if at > 0 && at == window.len {
        return Ok(None);
    }
    // Magic number, then the frame header descriptor: bit 2 says checksum.
    let mut head = [0; 5];
    window.at = at;
    window.read_exact(&mut head)?;
    if head[..4] != [0x28, 0xb5, 0x2f, 0xfd] || head[4] & 4 == 0 {
        return Err(Error::new(ErrorKind::InvalidData, "not a checksummed zstd frame"));
    }
    window.at = at;
    Ok(Some(zstd::Decoder::new(window)?.single_frame()))
}

impl std::io::Read for Stored {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while let Some(frame) = &mut self.frame {
            let read = frame.read(buf)?;
            if read > 0 || buf.is_empty() {
                return Ok(read);
            }
            let rest = self.frame.take().unwrap().finish();
            let unread = rest.buffer().len() as u64;
            let window = rest.into_inner();
            let at = window.at - unread;
            self.frame = next_frame(window, at)?;
        }
        Ok(0)
    }
}

/// The directory `path` is in.
pub(crate) fn beside(path: &std::path::Path) -> &std::path::Path {
    use std::path::Path;
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Whether the path has an entry, even if it is a dangling symlink.
pub(crate) fn entry_exists(path: &std::path::Path) -> std::io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}
