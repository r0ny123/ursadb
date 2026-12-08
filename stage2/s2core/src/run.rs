//! Sorted runs: the scratch files a parallel build spills and merges.
//!
//! A run holds the posting lists of a contiguous range of file ids, ordered
//! by gram kind, then gram. It is a sequence of frames, each a header of
//! four u32 (partition key, raw length, compressed length, CRC32C of the
//! header's first twelve bytes and the compressed bytes) and a zstd block,
//! closed by a header whose key is `END`.
//! A trailer follows with one u64 offset per partition covered by the build,
//! then a CRC32C of the offsets.
//! Empty partitions point to the next frame or the end marker. The frames
//! of one partition form a stream of varints. For each gram it holds
//! `2 * (gram - previous gram) + (1 if it has several ids)`, then the id
//! count less 2 if there are several ids, then the first id less the
//! lowest id the run may hold, then each gap to the previous id less 1.
//! Frames hold at most `FRAME` raw bytes, so a reader holds one frame
//! however long a list is. Each partition of a run
//! is read once, and they are finished in order, which lets the space a run
//! has given up be freed early.

use crate::codec::put_vlq;
use crate::{Kind, PARTITION_BITS};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use zstd::bulk::{Compressor, Decompressor};

/// Raw bytes per frame. A merge holds this much, raw and compressed, per run.
const FRAME: usize = 128 << 10;
const HEADER: usize = 16;
const UNREAD: u32 = u32::MAX - 1;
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
    starts: Vec<(u32, u64)>,
}

impl RunWriter {
    pub fn create(path: &Path, first_id: u32) -> io::Result<Self> {
        Ok(Self {
            file: BufWriter::with_capacity(1 << 20, File::create(path)?),
            // Fast compression for runs that will only be read during the build.
            zstd: Compressor::new(-8)?,
            first_id,
            key: END,
            last_gram: 0,
            raw: Vec::new(),
            packed: Vec::with_capacity(zstd::zstd_safe::compress_bound(FRAME)),
            bytes: 0,
            starts: Vec::new(),
        })
    }

    #[inline]
    fn enter_gram(&mut self, kind: Kind, gram: u32) -> io::Result<u64> {
        let key = key_of(kind, gram);
        if key != self.key {
            self.write_frames(true)?;
            self.starts.push((key, self.bytes));
            (self.key, self.last_gram) = (key, first_gram(key));
        }
        let delta = u64::from(gram - self.last_gram);
        self.last_gram = gram;
        Ok(delta)
    }

    #[inline]
    fn maybe_flush(&mut self) -> io::Result<()> {
        if self.raw.len() >= FRAME {
            self.write_frames(false)?;
        }
        Ok(())
    }

    /// Adds a posting list. Lists come in the order the segment writer wants
    /// them, with ascending ids no lower than the run's first.
    #[inline]
    pub fn push(&mut self, kind: Kind, gram: u32, ids: &[u32]) -> io::Result<()> {
        let delta = self.enter_gram(kind, gram)?;
        let several = ids.len() > 1;
        put_vlq(&mut self.raw, delta << 1 | u64::from(several));
        if several {
            put_vlq(&mut self.raw, ids.len() as u64 - 2);
        }
        put_vlq(&mut self.raw, u64::from(ids[0] - self.first_id));
        for pair in ids.windows(2) {
            put_vlq(&mut self.raw, u64::from(pair[1] - pair[0] - 1));
        }
        self.maybe_flush()
    }

    #[inline]
    pub fn push_one(&mut self, kind: Kind, gram: u32, id: u32) -> io::Result<()> {
        let delta = self.enter_gram(kind, gram)?;
        let delta = delta << 1;
        let id = u64::from(id - self.first_id);
        if delta | id < 128 {
            self.raw.extend_from_slice(&[delta as u8, id as u8]);
        } else {
            put_vlq(&mut self.raw, delta);
            put_vlq(&mut self.raw, id);
        }
        self.maybe_flush()
    }

    /// Writes the full frames in the buffer, and with `all` the partial one too.
    fn write_frames(&mut self, all: bool) -> io::Result<()> {
        let mut done = 0;
        while self.raw.len() - done >= FRAME || (all && done < self.raw.len()) {
            let frame = &self.raw[done..self.raw.len().min(done + FRAME)];
            done += frame.len();
            self.packed.clear();
            self.zstd.compress_to_buffer(frame, &mut self.packed)?;
            let crc =
                frame_crc([self.key, frame.len() as u32, self.packed.len() as u32], &self.packed);
            self.header(self.key, frame.len(), self.packed.len(), crc)?;
            self.file.write_all(&self.packed)?;
            self.bytes += self.packed.len() as u64;
        }
        self.raw.drain(..done);
        Ok(())
    }

    fn header(&mut self, key: u32, raw: usize, packed: usize, crc: u32) -> io::Result<()> {
        let mut buf = [0u8; HEADER];
        buf[0..4].copy_from_slice(&key.to_le_bytes());
        buf[4..8].copy_from_slice(&(raw as u32).to_le_bytes());
        buf[8..12].copy_from_slice(&(packed as u32).to_le_bytes());
        buf[12..16].copy_from_slice(&crc.to_le_bytes());
        self.file.write_all(&buf)?;
        self.bytes += HEADER as u64;
        Ok(())
    }

    /// Indexes the build's `keys` in order, syncs the run and returns its size.
    pub fn finish(mut self, keys: impl Iterator<Item = u32>) -> io::Result<u64> {
        self.write_frames(true)?;
        let end = self.bytes;
        self.header(END, 0, 0, frame_crc([END, 0, 0], &[]))?;
        let mut starts = self.starts.into_iter().peekable();
        let mut index = Vec::with_capacity(8 * starts.len() + 4);
        for key in keys {
            let offset = starts.peek().map_or(end, |&(_, offset)| offset);
            index.extend_from_slice(&offset.to_le_bytes());
            starts.next_if(|&(start, _)| start == key);
        }
        debug_assert!(starts.next().is_none());
        index.extend_from_slice(&crc32c::crc32c(&index).to_le_bytes());
        self.file.write_all(&index)?;
        self.file.flush()?;
        self.file.get_ref().sync_all()?;
        Ok(self.bytes + index.len() as u64)
    }
}

/// CRC32C of a frame: its header's key and lengths, then its compressed bytes.
fn frame_crc(words: [u32; 3], packed: &[u8]) -> u32 {
    let mut head = [0u8; 12];
    for (at, word) in words.iter().enumerate() {
        head[4 * at..4 * at + 4].copy_from_slice(&word.to_le_bytes());
    }
    crc32c::crc32c_append(crc32c::crc32c(&head), packed)
}

/// Checks a frame's CRC against its compressed bytes.
fn check_frame([key, raw, packed, crc]: [u32; 4], frame: &[u8]) -> io::Result<()> {
    if frame_crc([key, raw, packed], frame) != crc {
        return Err(corrupt());
    }
    Ok(())
}

/// Frame header with checked key and lengths. The end marker is checked
/// whole here and comes back as `[END, 0, 0, 0]`; a frame's CRC is checked
/// with its bytes.
fn parse_header(header: &[u8; HEADER]) -> io::Result<[u32; 4]> {
    let words = [0, 4, 8, 12].map(|at| u32::from_le_bytes(header[at..at + 4].try_into().unwrap()));
    let [key, raw, packed, crc] = words;
    if key == END {
        if raw != 0 || packed != 0 || crc != frame_crc([END, 0, 0], &[]) {
            return Err(corrupt());
        }
        return Ok([END, 0, 0, 0]);
    }
    let fits = raw as usize <= FRAME && packed as usize <= zstd::zstd_safe::compress_bound(FRAME);
    if !fits || raw == 0 || key >> PARTITION_BITS > 2 {
        return Err(corrupt());
    }
    Ok(words)
}

/// Reads the partition offsets and adds the offset of the end marker.
pub(crate) fn partition_starts(file: &File, bytes: u64, count: usize) -> io::Result<Vec<u64>> {
    let mut trailer = vec![0; HEADER + 8 * count + 4];
    let end = bytes.checked_sub(trailer.len() as u64).ok_or_else(corrupt)?;
    file.read_exact_at(&mut trailer, end)?;
    let (offsets, crc) = trailer[HEADER..].split_last_chunk::<4>().unwrap();
    if parse_header(trailer[..HEADER].try_into().unwrap())? != [END, 0, 0, 0]
        || crc32c::crc32c(offsets) != u32::from_le_bytes(*crc)
    {
        return Err(corrupt());
    }
    let mut starts = Vec::with_capacity(count + 1);
    starts.extend(offsets.chunks_exact(8).map(|word| u64::from_le_bytes(word.try_into().unwrap())));
    starts.push(end);
    if starts[0] != 0 || !starts.is_sorted() {
        return Err(corrupt());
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
    end: Option<u64>,
    /// The header of the next frame to load.
    next: [u32; 4],
    key: u32,
    raw: Vec<u8>,
    pos: usize,
    /// The gram [`next_gram`](Self::next_gram) last returned, and how many ids it has left.
    gram: u32,
    count: usize,
}

/// The offset of a reader that has not been moved to a partition yet.
const UNSEEKED: u64 = u64::MAX;

impl RunReader {
    /// Reads nothing until the first seek, and refuses to be read before it.
    pub fn new(file: Arc<File>, first_id: u32) -> Self {
        Self {
            file,
            first_id,
            offset: UNSEEKED,
            end: None,
            next: [END, 0, 0, 0],
            key: 0,
            raw: Vec::new(),
            pos: 0,
            gram: 0,
            count: 0,
        }
    }

    /// Moves to `offset`, where a partition starts. With the offset where
    /// it ends, an empty partition is not read at all.
    pub fn seek(&mut self, offset: u64, end: Option<u64>) -> io::Result<()> {
        (self.offset, self.end, self.pos) = (offset, end, 0);
        self.raw.clear();
        if end == Some(offset) {
            // As if the frame at `offset` were of a later partition.
            self.next = [END, 0, 0, 0];
            return Ok(());
        }
        if end.is_some() {
            // Defer the first read to `byte()`, which fetches header + frame together.
            self.next = [UNREAD, 0, 0, 0];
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
        if self.offset == UNSEEKED
            || self.pos != self.raw.len()
            || (self.next[0] != UNREAD && self.next[0] < key)
        {
            return Err(corrupt());
        }
        (self.key, self.gram) = (key, first_gram(key));
        Ok(())
    }

    /// Whether everything up to the end marker has been read.
    pub fn at_end(&self) -> bool {
        self.next[0] == END
    }

    /// The next byte of the partition, or `None` at its end.
    fn byte(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u8>> {
        if self.pos == self.raw.len() {
            if self.next[0] == UNREAD {
                let end = self.end.unwrap();
                let avail = end.checked_sub(self.offset).ok_or_else(corrupt)?;
                if avail < HEADER as u64 {
                    return Err(corrupt());
                }
                let grab = (avail as usize).min(64 << 10);
                let buf = &mut unpack.packed;
                buf.resize(grab, 0);
                self.file.read_exact_at(buf, self.offset)?;
                let header = parse_header(buf[..HEADER].try_into().unwrap())?;
                let [key, raw, packed, _] = header;
                if key < self.key {
                    return Err(corrupt());
                }
                if key != self.key {
                    self.next = header;
                    return Ok(None);
                }
                let need = HEADER + packed as usize;
                if avail < need as u64 {
                    return Err(corrupt());
                }
                if grab < need {
                    buf.resize(need, 0);
                    self.file.read_exact_at(&mut buf[grab..], self.offset + grab as u64)?;
                }
                let frame = &buf[HEADER..need];
                self.raw.clear();
                self.raw.reserve(FRAME);
                check_frame(header, frame)?;
                if unpack.zstd.decompress_to_buffer(frame, &mut self.raw)? != raw as usize {
                    return Err(corrupt());
                }
                self.pos = 0;
                self.offset += need as u64;
                self.next = if self.offset == end {
                    [END, 0, 0, 0]
                } else if grab >= need + HEADER {
                    parse_header(buf[need..need + HEADER].try_into().unwrap())?
                } else {
                    let mut next_hdr = [0; HEADER];
                    self.file.read_exact_at(&mut next_hdr, self.offset)?;
                    parse_header(&next_hdr)?
                };
            } else {
                let next = self.next;
                let [key, raw, packed, _] = next;
                if key != self.key {
                    return Ok(None);
                }
                let packed = packed as usize;
                let next_offset = self.offset + (HEADER + packed) as u64;
                if self.end.is_some_and(|end| next_offset > end) {
                    return Err(corrupt());
                }
                let at_end = self.end == Some(next_offset);
                let extra = if at_end { 0 } else { HEADER };
                let buffer = &mut unpack.packed;
                buffer.resize(packed + extra, 0);
                self.file.read_exact_at(buffer, self.offset + HEADER as u64)?;
                let (frame, header) = buffer.split_at(packed);
                self.raw.clear();
                self.raw.reserve(FRAME);
                check_frame(next, frame)?;
                if unpack.zstd.decompress_to_buffer(frame, &mut self.raw)? != raw as usize {
                    return Err(corrupt());
                }
                self.pos = 0;
                self.offset = next_offset;
                self.next =
                    if at_end { [END, 0, 0, 0] } else { parse_header(header.try_into().unwrap())? };
            }
        }
        self.pos += 1;
        Ok(Some(self.raw[self.pos - 1]))
    }

    /// The next varint of the partition, or `None` at its end.
    #[inline(always)]
    fn next_value(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u64>> {
        let pos = self.pos;
        if pos < self.raw.len() {
            let b0 = self.raw[pos];
            if b0 < 128 {
                self.pos = pos + 1;
                return Ok(Some(u64::from(b0)));
            }
            if pos + 1 < self.raw.len() {
                let b1 = self.raw[pos + 1];
                if b1 < 128 {
                    self.pos = pos + 2;
                    return Ok(Some(u64::from(b0 & 127) | (u64::from(b1) << 7)));
                }
            }
            if let Some((value, len)) = fast_vlq_multi(&self.raw[pos..], b0) {
                self.pos = pos + len;
                return Ok(Some(value));
            }
        }
        self.next_value_slow(unpack)
    }

    #[cold]
    fn next_value_slow(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u64>> {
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

    #[inline(always)]
    fn value(&mut self, unpack: &mut Unpacker) -> io::Result<u64> {
        self.next_value(unpack)?.ok_or_else(corrupt)
    }

    /// The next gram of the partition, if it has one. Its ids must be taken
    /// with [`ids`](Self::ids) before the gram after it is asked for.
    #[inline]
    pub fn next_gram(&mut self, unpack: &mut Unpacker) -> io::Result<Option<u32>> {
        let Some(head) = self.next_value(unpack)? else {
            return Ok(None);
        };
        self.gram = u32::try_from(u64::from(self.gram) + (head >> 1)).map_err(|_| corrupt())?;
        self.count = if head & 1 == 0 { 1 } else { self.value(unpack)? as usize + 2 };
        Ok(Some(self.gram))
    }

    #[inline(always)]
    pub fn count(&self) -> usize {
        self.count
    }

    #[inline(always)]
    pub fn single_id(&mut self, unpack: &mut Unpacker) -> io::Result<u32> {
        let delta = self.value(unpack)?;
        u32::try_from(u64::from(self.first_id) + delta).map_err(|_| corrupt())
    }

    /// Appends the ids of the current gram to `out`.
    #[inline]
    pub fn ids(&mut self, unpack: &mut Unpacker, out: &mut Vec<u32>) -> io::Result<()> {
        if self.count == 1 {
            let delta = self.value(unpack)?;
            let id = u32::try_from(u64::from(self.first_id) + delta).map_err(|_| corrupt())?;
            out.push(id);
            return Ok(());
        }
        // A corrupt count can be huge; a frame holds no more ids than bytes.
        out.reserve(self.count.min(FRAME));
        let mut pos = self.pos;
        if self.raw.len() - pos >= 5 * self.count {
            let raw = &self.raw;
            let (delta0, len0) = fast_vlq_slice(&raw[pos..]).ok_or_else(corrupt)?;
            pos += len0;
            let mut id = u64::from(self.first_id) + delta0;
            out.push(u32::try_from(id).map_err(|_| corrupt())?);
            for _ in 1..self.count {
                let b0 = raw[pos];
                let (gap, len) = if b0 < 128 {
                    (u64::from(b0), 1)
                } else {
                    fast_vlq_multi(&raw[pos..], b0).ok_or_else(corrupt)?
                };
                pos += len;
                id += gap + 1;
                out.push(u32::try_from(id).map_err(|_| corrupt())?);
            }
            self.pos = pos;
            return Ok(());
        }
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

#[inline(always)]
fn fast_vlq_slice(buf: &[u8]) -> Option<(u64, usize)> {
    let &b0 = buf.first()?;
    if b0 < 128 {
        return Some((u64::from(b0), 1));
    }
    fast_vlq_multi(buf, b0)
}

#[inline(always)]
fn fast_vlq_multi(buf: &[u8], b0: u8) -> Option<(u64, usize)> {
    if buf.len() < 5 {
        return None;
    }
    let b1 = buf[1];
    let mut v = u64::from(b0 & 127) | (u64::from(b1 & 127) << 7);
    if b1 < 128 {
        return Some((v, 2));
    }
    let b2 = buf[2];
    v |= u64::from(b2 & 127) << 14;
    if b2 < 128 {
        return Some((v, 3));
    }
    let b3 = buf[3];
    v |= u64::from(b3 & 127) << 21;
    if b3 < 128 {
        return Some((v, 4));
    }
    let b4 = buf[4];
    (b4 < 128).then_some((v | (u64::from(b4) << 28), 5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reader_must_be_moved_to_a_partition_first() {
        let file = Arc::new(tempfile::tempfile().unwrap());
        let mut reader = RunReader::new(file, 0);
        assert!(reader.enter(1).is_err());
    }

    #[test]
    fn a_corrupt_id_count_is_an_error() {
        // One gram with 2^34 + 2 ids, as the count claims, but a single id.
        let raw = [1, 0x80, 0x80, 0x80, 0x80, 0x40, 0];
        let packed = zstd::bulk::compress(&raw, 1).unwrap();
        let mut run = Vec::new();
        run.extend(frame(0, &raw, &packed));
        run.extend(end_marker());
        let file = tempfile::tempfile().unwrap();
        file.write_all_at(&run, 0).unwrap();

        let (mut reader, mut unpack) =
            (RunReader::new(Arc::new(file), 0), Unpacker::new().unwrap());
        reader.seek(0, None).unwrap();
        reader.enter(0).unwrap();
        assert_eq!(reader.next_gram(&mut unpack).unwrap(), Some(0));
        let mut ids = Vec::new();
        assert!(reader.ids(&mut unpack, &mut ids).is_err());
        assert!(ids.capacity() <= FRAME);
    }

    fn frame(key: u32, raw: &[u8], packed: &[u8]) -> Vec<u8> {
        let words = [key, raw.len() as u32, packed.len() as u32];
        let mut out: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        out.extend(frame_crc(words, packed).to_le_bytes());
        out.extend(packed);
        out
    }

    fn end_marker() -> Vec<u8> {
        let words = [END, 0, 0, frame_crc([END, 0, 0], &[])];
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    #[test]
    fn a_damaged_frame_header_is_an_error() {
        // Two partitions of one gram each; then damage the first header's
        // key, either to the second partition or to the end marker.
        let raw = [1, 0];
        let packed = zstd::bulk::compress(&raw, 1).unwrap();
        let mut run = frame(0, &raw, &packed);
        run.extend(frame(1, &raw, &packed));
        run.extend(end_marker());
        for key in [1, END] {
            let mut bad = run.clone();
            bad[..4].copy_from_slice(&key.to_le_bytes());
            let file = tempfile::tempfile().unwrap();
            file.write_all_at(&bad, 0).unwrap();
            let (mut reader, mut unpack) =
                (RunReader::new(Arc::new(file), 0), Unpacker::new().unwrap());
            let read = reader.seek(0, None).and_then(|()| reader.enter(0));
            let read = read.and_then(|()| reader.next_gram(&mut unpack));
            let read =
                read.and_then(|_| reader.enter(1)).and_then(|()| reader.next_gram(&mut unpack));
            assert!(read.is_err(), "key {key:#x} was accepted");
        }
    }
}
