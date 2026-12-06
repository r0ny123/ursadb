//! Sorted runs: the scratch files a parallel build spills and merges.
//!
//! A run holds the posting lists of a contiguous range of file ids, ordered
//! by gram kind, then gram. It is a sequence of frames, each a header of
//! three u32 (partition key, raw length, compressed length) and a zstd block,
//! closed by a header whose key is `END`. The frames of one partition, put
//! together, are a stream of varints: per gram, `2 * (gram - previous gram) +
//! (1 if it has several ids)`, the id count less 2 if it has several, the
//! first id less the lowest id the run may hold, then each gap to the
//! previous id less 1. The stream is cut into frames wherever `FRAME` bytes are full, so
//! a reader holds one frame however long a list is. Each partition of a run
//! is read once, and they are finished in order, which lets the space a run
//! has given up be freed early.

use crate::codec::{get_vlq, put_vlq};
use crate::{Kind, PARTITION_BITS};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use zstd::bulk::{Compressor, Decompressor};

/// Raw bytes per frame. A merge holds this much, raw and compressed, per run.
const FRAME: usize = 128 << 10;
const HEADER: usize = 12;
const END: u32 = u32::MAX;

/// Where a partition sorts within a run.
pub(crate) fn key(kind: Kind, partition: u32) -> u32 {
    (kind as u32) << PARTITION_BITS | partition
}

pub(crate) fn key_of(kind: Kind, gram: u32) -> u32 {
    key(kind, kind.partition(gram))
}

/// The first gram of the partition `key`, which gram deltas start from.
fn first_gram(key: u32) -> u32 {
    let kind = Kind::ALL[(key >> PARTITION_BITS) as usize];
    (key & ((1 << PARTITION_BITS) - 1)) << (kind.key_bits() - PARTITION_BITS)
}

fn corrupt() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "corrupt run file")
}

pub(crate) struct RunWriter {
    file: BufWriter<File>,
    zstd: Compressor<'static>,
    first_id: u32,
    key: u32,
    last_gram: u32,
    raw: Vec<u8>,
    packed: Vec<u8>,
    bytes: u64,
}

impl RunWriter {
    pub fn create(path: &Path, first_id: u32) -> io::Result<Self> {
        Ok(Self {
            file: BufWriter::with_capacity(1 << 20, File::create(path)?),
            zstd: Compressor::new(1)?,
            first_id,
            key: END,
            last_gram: 0,
            raw: Vec::new(),
            packed: Vec::with_capacity(zstd::zstd_safe::compress_bound(FRAME)),
            bytes: 0,
        })
    }

    /// Adds a posting list. Lists come in the order the segment writer wants
    /// them, with ascending ids no lower than the run's first.
    pub fn push(&mut self, kind: Kind, gram: u32, ids: &[u32]) -> io::Result<()> {
        let key = key_of(kind, gram);
        if key != self.key {
            self.write_frames(true)?;
            (self.key, self.last_gram) = (key, first_gram(key));
        }
        let several = ids.len() > 1;
        put_vlq(&mut self.raw, u64::from(gram - self.last_gram) << 1 | u64::from(several));
        self.last_gram = gram;
        if several {
            put_vlq(&mut self.raw, ids.len() as u64 - 2);
        }
        put_vlq(&mut self.raw, u64::from(ids[0] - self.first_id));
        for pair in ids.windows(2) {
            put_vlq(&mut self.raw, u64::from(pair[1] - pair[0] - 1));
        }
        self.write_frames(false)
    }

    /// Writes the full frames in the buffer, and with `all` the partial one too.
    fn write_frames(&mut self, all: bool) -> io::Result<()> {
        let mut done = 0;
        while self.raw.len() - done >= FRAME || (all && done < self.raw.len()) {
            let frame = &self.raw[done..self.raw.len().min(done + FRAME)];
            done += frame.len();
            self.packed.clear();
            self.zstd.compress_to_buffer(frame, &mut self.packed)?;
            self.header(self.key, frame.len(), self.packed.len())?;
            self.file.write_all(&self.packed)?;
            self.bytes += self.packed.len() as u64;
        }
        self.raw.drain(..done);
        Ok(())
    }

    fn header(&mut self, key: u32, raw: usize, packed: usize) -> io::Result<()> {
        for word in [key, raw as u32, packed as u32] {
            self.file.write_all(&word.to_le_bytes())?;
        }
        self.bytes += HEADER as u64;
        Ok(())
    }

    /// Closes the run, makes it durable and returns its size.
    pub fn finish(mut self) -> io::Result<u64> {
        self.write_frames(true)?;
        self.header(END, 0, 0)?;
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Ok(self.bytes)
    }
}

/// Key and lengths of a frame, checked.
fn parse_header(header: &[u8; HEADER]) -> io::Result<[u32; 3]> {
    let words = [0, 4, 8].map(|at| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()));
    let [key, raw, packed] = words;
    let fits = raw as usize <= FRAME && packed as usize <= zstd::zstd_safe::compress_bound(FRAME);
    if key != END && (!fits || raw == 0 || key >> PARTITION_BITS > 2) {
        return Err(corrupt());
    }
    Ok(words)
}

/// For each of `keys`, ascending, the offset of the first frame in the run
/// in `file` whose key is not lower, then the offset of its end marker.
/// Reads only frame headers, from `offset` on.
pub(crate) fn partition_starts(file: &File, offset: u64, keys: &[u32]) -> io::Result<Vec<u64>> {
    let (mut offset, mut header) = (offset, [0; HEADER]);
    let mut read = |offset| -> io::Result<[u32; 3]> {
        file.read_exact_at(&mut header, offset)?;
        parse_header(&header)
    };
    let [mut next, _, mut packed] = read(offset)?;
    let mut starts = Vec::with_capacity(keys.len() + 1);
    for &key in keys.iter().chain(&[END]) {
        while next < key {
            offset += (HEADER + packed as usize) as u64;
            let last = next;
            [next, _, packed] = read(offset)?;
            if next < last {
                return Err(corrupt());
            }
        }
        starts.push(offset);
    }
    Ok(starts)
}

/// What readers need only while they load a frame, shared by those of one merge.
pub(crate) struct Unpacker {
    zstd: Decompressor<'static>,
    /// A compressed frame and the header after it.
    packed: Vec<u8>,
}

impl Unpacker {
    pub fn new() -> io::Result<Self> {
        Ok(Self { zstd: Decompressor::new()?, packed: Vec::new() })
    }
}

/// Reads a run with positioned reads, so that readers can share its file.
pub(crate) struct RunReader {
    file: Arc<File>,
    first_id: u32,
    /// File offset of the header in `next`: everything before it has been read.
    pub offset: u64,
    /// Key and lengths of the next frame to load.
    next: [u32; 3],
    key: u32,
    raw: Vec<u8>,
    pos: usize,
    /// The gram [`next_gram`](Self::next_gram) last returned, and how many ids it has left.
    gram: u32,
    count: usize,
}

impl RunReader {
    /// Reads a run at `offset`: 0, or where an earlier reader stopped between partitions.
    pub fn new(file: Arc<File>, first_id: u32, offset: u64) -> io::Result<Self> {
        let mut reader = Self {
            file,
            first_id,
            offset,
            next: [0; 3],
            key: 0,
            raw: Vec::new(),
            pos: 0,
            gram: 0,
            count: 0,
        };
        reader.seek(offset, None)?;
        Ok(reader)
    }

    /// Moves to `offset`, where a partition starts, as `new` does. With the
    /// offset where it ends, an empty partition is not read at all.
    pub fn seek(&mut self, offset: u64, end: Option<u64>) -> io::Result<()> {
        (self.offset, self.pos) = (offset, 0);
        self.raw.clear();
        if end == Some(offset) {
            // As if the frame at `offset` were of a later partition.
            self.next = [END, 0, 0];
            return Ok(());
        }
        let mut header = [0; HEADER];
        self.file.read_exact_at(&mut header, offset)?;
        self.next = parse_header(&header)?;
        Ok(())
    }

    /// Moves on to the partition `key`. Partitions must be visited in order
    /// and each read to its end.
    pub fn enter(&mut self, key: u32) -> io::Result<()> {
        if self.pos != self.raw.len() || self.next[0] < key {
            return Err(corrupt());
        }
        (self.key, self.gram) = (key, first_gram(key));
        Ok(())
    }

    /// The next byte of the partition, or `None` at its end.
    fn byte(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u8>> {
        if self.pos == self.raw.len() {
            let [key, raw, packed] = self.next;
            if key != self.key {
                return Ok(None);
            }
            // The frame and the header after it, in one read.
            let (packed, buffer) = (packed as usize, &mut unpack.packed);
            buffer.resize(packed + HEADER, 0);
            self.file.read_exact_at(buffer, self.offset + HEADER as u64)?;
            let (frame, header) = buffer.split_at(packed);
            self.raw.clear();
            self.raw.reserve(FRAME);
            if unpack.zstd.decompress_to_buffer(frame, &mut self.raw)? != raw as usize {
                return Err(corrupt());
            }
            self.pos = 0;
            self.offset += (HEADER + packed) as u64;
            self.next = parse_header(header.try_into().unwrap())?;
        }
        self.pos += 1;
        Ok(Some(self.raw[self.pos - 1]))
    }

    /// The next varint of the partition, or `None` at its end.
    fn next_value(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u64>> {
        // Fast path: the varint lies within the frame at hand.
        if let Some(Ok((value, len))) = self.raw.get(self.pos..self.pos + 5).map(get_vlq) {
            self.pos += len;
            return Ok(Some(value));
        }
        let Some(mut byte) = self.byte(unpack)? else {
            return Ok(None);
        };
        let (mut value, mut shift) = (0, 0);
        loop {
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(Some(value));
            }
            shift += 7;
            byte = self.byte(unpack)?.filter(|_| shift < 35).ok_or_else(corrupt)?;
        }
    }

    fn value(&mut self, unpack: &mut Unpacker) -> io::Result<u64> {
        self.next_value(unpack)?.ok_or_else(corrupt)
    }

    /// The next gram of the partition, if it has one. Its ids must be taken
    /// with [`ids`](Self::ids) before the gram after it is asked for.
    pub fn next_gram(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u32>> {
        let Some(head) = self.next_value(unpack)? else {
            return Ok(None);
        };
        self.gram = u32::try_from(u64::from(self.gram) + (head >> 1)).map_err(|_| corrupt())?;
        self.count = if head & 1 == 0 { 1 } else { self.value(unpack)? as usize + 2 };
        Ok(Some(self.gram))
    }

    /// Appends the ids of the current gram to `out`.
    pub fn ids(&mut self, unpack: &mut Unpacker, out: &mut Vec<u32>) -> io::Result<()> {
        let mut id = u64::from(self.first_id) + self.value(unpack)?;
        for left in (0..self.count).rev() {
            out.push(u32::try_from(id).map_err(|_| corrupt())?);
            if left > 0 {
                id += self.value(unpack)? + 1;
            }
        }
        Ok(())
    }
}
