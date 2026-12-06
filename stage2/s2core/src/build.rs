//! Reference builder: everything in memory, one thread.

use crate::{grams, Error, FileEntry, Kind, Result, SegmentWriter, Slice};
use sha2::{Digest, Sha256};
use std::path::Path;

/// Builds a segment from whole files held in memory.
///
/// This is the simple, obviously-correct builder that faster ones are checked
/// against. It keeps every (gram, file) pair in memory, about 8 bytes each,
/// so it only suits small corpora.
pub struct Builder {
    caps: u32,
    slice: Option<Slice>,
    files: Vec<FileEntry>,
    /// Per gram kind, `gram << 32 | file id`.
    pairs: [Vec<u64>; 3],
}

impl Builder {
    /// With a `slice`, grams outside it are left out.
    pub fn new(caps: u32, slice: Option<Slice>) -> Self {
        Self { caps, slice, files: Vec::new(), pairs: Default::default() }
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
        let mut found: [Vec<u32>; 3] = Default::default();
        grams::scan(data, |kind, gram| {
            if self.slice.is_none_or(|slice| slice.contains(kind, gram)) {
                found[kind as usize].push(gram);
            }
        });
        for (pairs, mut found) in self.pairs.iter_mut().zip(found) {
            found.sort_unstable();
            found.dedup();
            pairs.extend(found.iter().map(|&gram| u64::from(gram) << 32 | u64::from(id)));
        }
        Ok(())
    }

    /// Writes the segment to `path`, which must not exist yet.
    pub fn finish(self, path: &Path) -> Result<()> {
        let mut writer =
            SegmentWriter::create(path, self.caps, self.slice, self.files.len() as u32)?;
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
        writer.finish(self.files)
    }
}
