//! The plan of a chunked build: every file's chunks and the unit of each.
//!
//! Made before anything is indexed, in two steps. Workers read every file
//! once, cut it and hash its chunks. One thread then goes through the chunks in order and gives
//! out the unit ids (see [`crate::units`]). A chunk whose hash was seen
//! before is read again, with the earlier chunk, and takes that chunk's unit
//! only if the bytes are equal. The plan takes 24 bytes of memory per chunk,
//! and the tables it is made with about twice that for a while.
//!
//! The plan keeps each chunk's hash. Whoever reads a chunk again checks it,
//! and the build fails if a file is not what it was: the grams of a chunk
//! are taken from one file for all the files it is in.

use super::{write_atomic, CHUNK};
use crate::{input_name, open_input, Chunking, Error, Form, Result, UnitTable};
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

type Inputs = [(u64, PathBuf, Form)];

#[derive(Clone, Copy)]
pub(super) struct Chunk {
    pub len: u32,
    pub unit: u32,
    /// The unit of the seam with the chunk before; unused in a file's first chunk.
    pub seam: u32,
    hash: u64,
}

pub(super) struct Plan {
    pub chunking: Chunking,
    /// What the hashes of this build are seeded with.
    seed: u64,
    /// Where each file's chunks start in `chunks`, and where the last one's end.
    starts: Vec<usize>,
    chunks: Vec<Chunk>,
    /// The id of the first unit each file brings in, and the unit count.
    /// Units get their ids in order, so the units a file brings in are the
    /// ones from its first up to the next file's.
    first_units: Vec<u32>,
    input_bytes: u64,
    unique_bytes: u64,
}

fn named(path: &Path, form: Form) -> impl Fn(io::Error) -> io::Error + '_ {
    move |e| io::Error::new(e.kind(), format!("{}: {e}", input_name(path, form)))
}

/// Reads one file and returns the hash and length of each of its chunks.
fn scan(
    (_, path, form): &(u64, PathBuf, Form),
    chunking: &Chunking,
    seed: u64,
    data: &mut Vec<u8>,
) -> io::Result<Vec<(u64, u32)>> {
    let mut file = open_input(path, *form).map_err(named(path, *form))?;
    let mut chunks = Vec::new();
    data.clear();
    loop {
        let read = (&mut file).take(CHUNK as u64).read_to_end(data).map_err(named(path, *form))?;
        let (last, mut at) = (read < CHUNK, 0);
        while at < data.len() {
            let Some(len) = chunking.cut(&data[at..]).or(last.then_some(data.len() - at)) else {
                break;
            };
            chunks.push((chunking.hash(seed, &data[at..at + len]), len as u32));
            at += len;
        }
        data.drain(..at);
        if last {
            return Ok(chunks);
        }
    }
}

/// Reads stretches of the inputs. A stored sample can only be read from its
/// start; the one last read stays open, to go on from where it stopped.
struct Stretches<'a> {
    inputs: &'a Inputs,
    open: Option<(u32, File)>,
    stored: Option<(u32, u64, Box<dyn Read>)>,
}

impl Stretches<'_> {
    fn read(&mut self, file: u32, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let (_, path, form) = &self.inputs[file as usize];
        let named = || named(path, *form);
        if *form == Form::Raw {
            if self.open.as_ref().is_none_or(|open| open.0 != file) {
                self.open = Some((file, File::open(path).map_err(named())?));
            }
            return self.open.as_ref().unwrap().1.read_exact_at(out, offset).map_err(named());
        }
        if self.stored.as_ref().is_none_or(|open| open.0 != file || open.1 > offset) {
            #[cfg(test)]
            super::tests::STORED_OPENS.set(super::tests::STORED_OPENS.get() + 1);
            self.stored = Some((file, 0, open_input(path, *form).map_err(named())?));
        }
        let (_, at, input) = self.stored.as_mut().unwrap();
        let skipped = io::copy(&mut input.take(offset - *at), &mut io::sink());
        *at += skipped.map_err(named())?;
        input.read_exact(out).map_err(named())?;
        *at += out.len() as u64;
        Ok(())
    }
}

impl Plan {
    /// Reads the inputs with `workers` threads and plans their units.
    /// Keeps up to one worker's `run_bytes` of decoded chunks for comparisons.
    pub fn make(
        inputs: &Inputs,
        chunking: Chunking,
        workers: usize,
        run_bytes: usize,
    ) -> Result<Self> {
        let seed = RandomState::new().build_hasher().finish();
        let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
        let scan_all = || {
            let (mut found, mut data) = (Vec::new(), Vec::new());
            while !failed.load(Ordering::Relaxed) {
                let at = next.fetch_add(1, Ordering::Relaxed);
                let Some(input) = inputs.get(at) else {
                    break;
                };
                match scan(input, &chunking, seed, &mut data) {
                    Ok(chunks) => found.push((at, chunks)),
                    Err(error) => {
                        failed.store(true, Ordering::Relaxed);
                        return Err(error);
                    }
                }
            }
            Ok(found)
        };
        let mut scanned = vec![Vec::new(); inputs.len()];
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..workers).map(|_| scope.spawn(scan_all)).collect();
            for worker in workers {
                for (at, chunks) in worker.join().unwrap()? {
                    scanned[at] = chunks;
                }
            }
            Ok::<(), io::Error>(())
        })?;

        let mut plan = Self {
            chunking,
            seed,
            starts: vec![0],
            chunks: Vec::with_capacity(scanned.iter().map(Vec::len).sum()),
            first_units: Vec::with_capacity(inputs.len() + 1),
            input_bytes: 0,
            unique_bytes: 0,
        };
        // By hash, the first chunk with it; by a chunk's place, what to
        // compare a later one with: file, offset, length and unit.
        let mut by_hash = HashMap::<u64, usize>::new();
        let mut firsts = Vec::<(u32, u64, u32, u32)>::new();
        // Only repeated hashes need a comparison. Save their first copies
        // while reading forwards, so we needn't decode a stored sample again.
        let mut repeated = HashSet::new();
        if inputs.iter().any(|input| input.2 != Form::Raw) {
            for &(hash, _) in scanned.iter().flatten() {
                if by_hash.insert(hash, 0).is_some() {
                    repeated.insert(hash);
                }
            }
            by_hash.clear();
        }
        let mut saved = HashMap::new();
        let mut left = run_bytes;
        let mut seams = HashMap::<[u32; 2], u32>::new();
        let stretches = || Stretches { inputs, open: None, stored: None };
        let (mut here, mut there) = (stretches(), stretches());
        let (mut ours, mut theirs) = (Vec::new(), Vec::new());
        let mut units = 0u32;
        let next = |units: &mut u32| {
            *units =
                units.checked_add(1).ok_or(Error::Invalid("too many units for one segment"))?;
            Ok::<u32, Error>(*units - 1)
        };
        for (file, chunks) in scanned.into_iter().enumerate() {
            plan.first_units.push(units);
            let (mut offset, mut before) = (0u64, None);
            for (hash, len) in chunks {
                let fetch = |reader: &mut Stretches, file, offset, data: &mut Vec<u8>| {
                    data.resize(len as usize, 0);
                    reader.read(file, offset, data)?;
                    plan.check(&inputs[file as usize].1, hash, data)
                };
                // Chunks with one hash and different bytes are found under
                // keys that follow from the hash, in the order they came.
                let (mut key, mut read) = (hash, false);
                let unit = loop {
                    let Some(&first) = by_hash.get(&key) else {
                        if inputs[file].2 != Form::Raw
                            && len as usize <= left
                            && repeated.contains(&hash)
                        {
                            if !read {
                                fetch(&mut here, file as u32, offset, &mut ours)?;
                            }
                            saved.insert(firsts.len(), ours.clone());
                            left -= len as usize;
                        }
                        by_hash.insert(key, firsts.len());
                        firsts.push((file as u32, offset, len, next(&mut units)?));
                        plan.unique_bytes += u64::from(len);
                        break units - 1;
                    };
                    let (first_file, first_offset, first_len, unit) = firsts[first];
                    if first_len == len {
                        if !read {
                            fetch(&mut here, file as u32, offset, &mut ours)?;
                            read = true;
                        }
                        let earlier = if let Some(bytes) = saved.get(&first) {
                            bytes
                        } else {
                            fetch(&mut there, first_file, first_offset, &mut theirs)?;
                            &theirs
                        };
                        if &ours == earlier {
                            break unit;
                        }
                    }
                    key = key.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
                };
                let mut seam = 0;
                if let Some(before) = before {
                    seam = match seams.get(&[before, unit]) {
                        Some(&seam) => seam,
                        None => {
                            seams.insert([before, unit], next(&mut units)?);
                            units - 1
                        }
                    };
                }
                plan.chunks.push(Chunk { len, unit, seam, hash });
                (offset, before) = (offset + u64::from(len), Some(unit));
            }
            plan.starts.push(plan.chunks.len());
            plan.input_bytes += offset;
        }
        plan.first_units.push(units);
        Ok(plan)
    }

    /// Fails unless `data`, read from the file at `path`, has the hash
    /// `hash`, as it had when the plan was made.
    fn check(&self, path: &Path, hash: u64, data: &[u8]) -> io::Result<()> {
        if self.chunking.hash(self.seed, data) == hash {
            return Ok(());
        }
        Err(named(path, Form::Raw)(io::Error::other("the file changed during the build")))
    }

    /// Fails unless `data` is the chunk `chunk` of the file at `path`.
    pub fn check_chunk(&self, path: &Path, chunk: &Chunk, data: &[u8]) -> io::Result<()> {
        self.check(path, chunk.hash, data)
    }

    pub fn units(&self) -> u32 {
        *self.first_units.last().unwrap()
    }

    /// The file that brings in `unit`, and the units it brings in.
    pub fn file_of(&self, unit: u32) -> (u32, Range<u32>) {
        let file = self.first_units.partition_point(|&first| first <= unit) - 1;
        (file as u32, self.first_units[file]..self.first_units[file + 1])
    }

    pub fn chunks(&self, file: u32) -> &[Chunk] {
        &self.chunks[self.starts[file as usize]..self.starts[file as usize + 1]]
    }

    /// The units and the files each one is in.
    pub fn table(&self) -> UnitTable {
        UnitTable::new(self.chunking, [self.input_bytes, self.unique_bytes], self.units(), |add| {
            for file in 0..self.starts.len() as u32 - 1 {
                for (at, chunk) in self.chunks(file).iter().enumerate() {
                    add(file, chunk.unit);
                    if at > 0 {
                        add(file, chunk.seam);
                    }
                }
            }
        })
    }

    /// Saves the plan at `path`: the two byte counts, the chunk count and
    /// the seed as u64, each file's chunk count as u32, each chunk's length,
    /// unit and seam as u32 and its hash in two, and a CRC32C of all that.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(36 + 4 * self.starts.len() + 20 * self.chunks.len());
        for word in [self.input_bytes, self.unique_bytes, self.chunks.len() as u64, self.seed] {
            bytes.extend(word.to_le_bytes());
        }
        let counts = self.starts.windows(2).map(|pair| (pair[1] - pair[0]) as u32);
        bytes.extend(counts.flat_map(u32::to_le_bytes));
        let words = self.chunks.iter().flat_map(|chunk| {
            [chunk.len, chunk.unit, chunk.seam, chunk.hash as u32, (chunk.hash >> 32) as u32]
        });
        bytes.extend(words.flat_map(u32::to_le_bytes));
        bytes.extend(crc32c::crc32c(&bytes).to_le_bytes());
        write_atomic(path, &bytes)
    }

    /// Reads back the plan of `files` files saved at `path`, if there is one.
    pub fn load(path: &Path, files: usize, chunking: Chunking) -> Result<Option<Self>> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let bad = Error::Invalid("the saved plan of units is damaged");
        let Some((body, crc)) = bytes.split_last_chunk::<4>() else {
            return Err(bad);
        };
        let long =
            |at: usize| body.get(at..at + 8).map(|w| u64::from_le_bytes(w.try_into().unwrap()));
        let (Some(input_bytes), Some(unique_bytes), Some(count), Some(seed)) =
            (long(0), long(8), long(16), long(24))
        else {
            return Err(bad);
        };
        let sound = crc32c::crc32c(body) == u32::from_le_bytes(*crc)
            && count.checked_mul(20).and_then(|len| len.checked_add(32 + 4 * files as u64))
                == Some(body.len() as u64);
        if !sound {
            return Err(bad);
        }
        let mut words =
            body[32..].chunks_exact(4).map(|word| u32::from_le_bytes(word.try_into().unwrap()));
        let mut plan = Self {
            chunking,
            seed,
            starts: vec![0],
            chunks: Vec::with_capacity(count as usize),
            first_units: Vec::with_capacity(files + 1),
            input_bytes,
            unique_bytes,
        };
        for _ in 0..files {
            let end = plan.starts.last().unwrap() + words.next().unwrap() as usize;
            plan.starts.push(end);
        }
        if *plan.starts.last().unwrap() != count as usize {
            return Err(bad);
        }
        // A unit is new where it is one more than all before it.
        let mut units = 0u32;
        for file in 0..files {
            plan.first_units.push(units);
            for at in plan.starts[file]..plan.starts[file + 1] {
                let mut word = || words.next().unwrap();
                let (len, unit, seam) = (word(), word(), word());
                let hash = u64::from(word()) | u64::from(word()) << 32;
                let chunk = Chunk { len, unit, seam, hash };
                let seam = (at > plan.starts[file]).then_some(chunk.seam);
                for unit in [Some(chunk.unit), seam].into_iter().flatten() {
                    if unit > units || units == u32::MAX {
                        return Err(bad);
                    }
                    units += u32::from(unit == units);
                }
                plan.chunks.push(chunk);
            }
        }
        plan.first_units.push(units);
        Ok(Some(plan))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first copy of a chunk is checked like the later ones.
    #[test]
    fn check_refuses_changed_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        std::fs::write(&path, b"same bytes").unwrap();
        let inputs = [(0, path.clone(), Form::Raw), (1, path.clone(), Form::Raw)];
        let plan = Plan::make(&inputs, Chunking::default(), 1, 0).unwrap();
        let chunk = plan.chunks[0];
        plan.check_chunk(&path, &chunk, b"same bytes").unwrap();
        let error = plan.check_chunk(&path, &chunk, b"other data").unwrap_err();
        assert!(error.to_string().contains("changed during the build"));
    }
}
