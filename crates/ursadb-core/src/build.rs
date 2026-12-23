//! Reference builder: everything in memory, one thread.

use crate::{
    grams, Chunking, Error, FileEntry, Kind, Result, SegmentWriter, Slice, UnitTable, CAP_ALL,
    CAP_SIZE,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// Builds a segment from whole files held in memory.
///
/// This is the simple, obviously-correct builder that faster ones are checked
/// against. It keeps every (gram, file) pair in memory, about 8 bytes each,
/// so it only suits small corpora. A chunked build keeps every distinct
/// chunk as well.
pub struct Builder {
    caps: u32,
    slice: Option<Slice>,
    files: Vec<FileEntry>,
    /// Per gram kind, `gram << 32 | id`, of the file or, where a chunked
    /// segment lists those, the unit.
    pairs: [Vec<u64>; 3],
    units: Option<Units>,
}

/// The units of a chunked build; see [`crate::units`].
struct Units {
    chunking: Chunking,
    chunks: HashMap<Vec<u8>, u32>,
    seams: HashMap<[u32; 2], u32>,
    count: u32,
    /// The units of each file, in order.
    of_file: Vec<Vec<u32>>,
    unique_bytes: u64,
}

impl Builder {
    /// With a `slice`, grams outside it are left out.
    pub fn new(caps: u32, slice: Option<Slice>) -> Self {
        Self { caps, slice, files: Vec::new(), pairs: Default::default(), units: None }
    }

    /// A builder of a chunked segment, which indexes units cut as `chunking` says.
    pub fn chunked(caps: u32, slice: Option<Slice>, chunking: Chunking) -> Result<Self> {
        let units = Units {
            chunking: chunking.checked()?,
            chunks: HashMap::new(),
            seams: HashMap::new(),
            count: 0,
            of_file: Vec::new(),
            unique_bytes: 0,
        };
        Ok(Self { units: Some(units), ..Self::new(caps, slice) })
    }

    /// Adds a file; it gets the next file id.
    pub fn add(&mut self, catalog_id: u64, data: &[u8]) -> Result<()> {
        let id = u32::try_from(self.files.len())
            .map_err(|_| Error::Invalid("too many files for one segment"))?;
        self.files.push(FileEntry {
            catalog_id,
            size: data.len() as u64,
            sha256: Sha256::digest(data).into(),
        });
        let Some(mut units) = self.units.take() else {
            let head = &data[..data.len().min(grams::HEAD)];
            let g4 = |bytes: &[u8]| u32::from_be_bytes(bytes.try_into().unwrap());
            let packed = self.caps | CAP_SIZE == CAP_ALL
                && self.slice.is_none()
                && grams::is_packed(head.len(), || {
                    head.windows(4).map(g4).collect::<HashSet<_>>().len()
                });
            self.index(id, data, |kind, gram| {
                !packed || kind != Kind::G4 || grams::is_sampled(gram)
            });
            if packed {
                self.pairs[Kind::W4 as usize].push(u64::from(grams::PACKED) << 32 | u64::from(id));
            }
            return Ok(());
        };
        self.index(id, data, |kind, _| !kind.lists_units());
        let mut next = || {
            units.count = units.count.checked_add(1).ok_or(Error::Invalid("too many units"))?;
            Ok::<u32, Error>(units.count - 1)
        };
        let (mut of_file, mut at, mut before) = (Vec::new(), 0, None);
        while at < data.len() {
            let len = units.chunking.cut(&data[at..]).unwrap_or(data.len() - at);
            let chunk = &data[at..at + len];
            let unit = match units.chunks.get(chunk) {
                Some(&unit) => unit,
                None => {
                    let unit = next()?;
                    units.chunks.insert(chunk.into(), unit);
                    units.unique_bytes += len as u64;
                    self.index(unit, chunk, |kind, _| kind.lists_units());
                    unit
                }
            };
            of_file.push(unit);
            if let Some((before, before_len)) = before {
                let seam = match units.seams.get(&[before, unit]) {
                    Some(&seam) => seam,
                    None => {
                        let seam = next()?;
                        units.seams.insert([before, unit], seam);
                        let seam_bytes = units.chunking.seam(&data[..at + len], before_len, at);
                        self.index(seam, seam_bytes, |kind, _| kind.lists_units());
                        seam
                    }
                };
                of_file.push(seam);
            }
            (at, before) = (at + len, Some((unit, len)));
        }
        units.of_file.push(of_file);
        self.units = Some(units);
        Ok(())
    }

    /// Lists `data`'s grams of the kinds `wanted` under `id`.
    fn index(&mut self, id: u32, data: &[u8], wanted: impl Fn(Kind, u32) -> bool) {
        let mut found: [Vec<u32>; 3] = Default::default();
        grams::scan(data, |kind, gram| {
            if wanted(kind, gram) && self.slice.is_none_or(|slice| slice.contains(kind, gram)) {
                found[kind as usize].push(gram);
            }
        });
        for (pairs, mut found) in self.pairs.iter_mut().zip(found) {
            found.sort_unstable();
            found.dedup();
            pairs.extend(found.iter().map(|&gram| u64::from(gram) << 32 | u64::from(id)));
        }
    }

    /// Writes the segment to `path`, which must not exist yet.
    pub fn finish(self, path: &Path) -> Result<()> {
        let mut writer =
            SegmentWriter::create(path, self.caps, self.slice, self.files.len() as u32)?;
        if let Some(units) = &self.units {
            writer = writer.chunked(units.count)?;
        }
        let mut ids = Vec::new();
        for (kind, mut pairs) in Kind::ALL.into_iter().zip(self.pairs) {
            if self.caps & kind.cap() == 0 {
                continue;
            }
            pairs.sort_unstable();
            for list in pairs.chunk_by(|a, b| a >> 32 == b >> 32) {
                ids.clear();
                ids.extend(list.iter().map(|&pair| pair as u32));
                writer.push(kind, (list[0] >> 32) as u32, &ids)?;
            }
        }
        let Some(units) = self.units else {
            return writer.finish(self.files);
        };
        let bytes = [self.files.iter().map(|file| file.size).sum(), units.unique_bytes];
        let table = UnitTable::new(units.chunking, bytes, units.count, |add| {
            for (file, of_file) in units.of_file.iter().enumerate() {
                of_file.iter().for_each(|&unit| add(file as u32, unit));
            }
        });
        writer.finish_chunked(self.files, &table)
    }
}
