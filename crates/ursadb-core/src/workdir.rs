//! The directory a build or a compaction works in, and how what it makes
//! gets to its place: complete, or not at all.

use crate::input::{named, Form};
use crate::{Error, Result, Segment};
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(crate) struct WorkDir {
    dir: PathBuf,
    segment: PathBuf,
    /// The directory itself, locked for as long as this is open.
    _lock: File,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// The directory `path` is in.
pub(crate) fn beside(path: &Path) -> &Path {
    path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// Locks a directory for as long as the returned file is open. A symbolic
/// link is refused: what is in the directory gets deleted.
fn lock(dir: &Path) -> Result<File> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(Error::Invalid("scratch directory is not a directory"));
    }
    let lock = File::open(dir)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => {
            Err(Error::Invalid("the scratch directory is in use by another run"))
        }
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// The number of a piece, from its file name.
fn piece_number(path: &Path) -> Option<usize> {
    path.file_name()?.to_str()?.strip_suffix(".piece")?.parse().ok()
}

impl WorkDir {
    /// Opens the directory for making `segment` out of `source`. None if the
    /// segment is in place already: then a run that was stopped only had to
    /// tidy up, which this does.
    pub fn open(
        kind: &str,
        segment: &Path,
        scratch: &Path,
        source: [u8; 32],
    ) -> Result<Option<Self>> {
        let name = segment.file_name().ok_or(Error::Invalid("segment path has no file name"))?;
        let mut dir = OsString::from(format!("s2-{kind}-"));
        dir.push(name);
        let dir = scratch.join(dir);
        // The segment gets to its place by a hard link.
        if fs::metadata(scratch)?.dev() != fs::metadata(beside(segment))?.dev() {
            return Err(Error::Invalid("scratch directory is not on the segment's filesystem"));
        }
        let in_place = fs::symlink_metadata(segment).is_ok();
        if in_place {
            let ours = Segment::open(segment)
                .is_ok_and(|found| found.source() == source && found.verify_checksums().is_ok());
            if !ours {
                let error = io::ErrorKind::AlreadyExists.into();
                return Err(named(segment, Form::Raw)(error).into());
            }
            // The link may be newer than the last sync of its directory.
            sync_dir(beside(segment))?;
            if !dir.exists() {
                return Ok(None);
            }
        } else if let Err(error) = fs::create_dir(&dir) {
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
        }
        sync_dir(scratch)?;
        let work = Self { _lock: lock(&dir)?, dir, segment: segment.into() };
        for entry in fs::read_dir(&work.dir)? {
            let path = entry?.path();
            if piece_number(&path).is_none() && !work.temporary().contains(&path) {
                return Err(Error::Invalid("scratch directory holds something else"));
            }
        }
        if in_place {
            work.remove()?;
            return Ok(None);
        }
        work.tidy()?;
        Ok(Some(work))
    }

    /// Removes the files of a run that did not finish.
    fn tidy(&self) -> io::Result<()> {
        self.temporary().iter().try_for_each(|path| remove_file(path))
    }

    /// Leaves only finished pieces behind, if there are any.
    pub fn give_up(self) {
        // Why the work failed is what counts, not that this did as well. The
        // directory stays if a piece is in it.
        let _ = self.tidy();
        let _ = fs::remove_dir(&self.dir);
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// The files that say nothing once whoever wrote them has stopped.
    fn temporary(&self) -> [PathBuf; 2] {
        [self.path("segment"), self.path("piece.tmp")]
    }

    /// The pieces that earlier runs finished. `source` tells what one must
    /// be made from, given those before it.
    pub fn pieces(&self, source: impl Fn(&[Segment]) -> [u8; 32]) -> Result<Vec<Segment>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            found.extend(piece_number(&path).map(|number| (number, path)));
        }
        found.sort();
        let mut pieces = Vec::new();
        for (number, path) in found {
            let piece = match Segment::open(&path) {
                Err(Error::UnsupportedVersion(_)) => None,
                piece => Some(piece?),
            };
            let is_next =
                |piece: &Segment| number == pieces.len() && piece.source() == source(&pieces);
            let Some(piece) = piece.filter(is_next) else {
                let error = "belongs to another build: an input, an option or the version of \
                             ursadb has changed, or a piece before it is missing; delete its \
                             directory to start over";
                return Err(named(&path, Form::Raw)(io::Error::other(error)).into());
            };
            pieces.push(piece);
        }
        Ok(pieces)
    }

    /// Makes the finished file at `path` a piece.
    pub fn add_piece(&self, path: &Path, number: usize) -> Result<Segment> {
        let to = self.path(&format!("{number}.piece"));
        fs::rename(path, &to)?;
        sync_dir(&self.dir)?;
        Segment::open(&to)
    }

    /// Puts the finished segment in its place and removes the directory.
    pub fn publish(self, path: &Path) -> Result<()> {
        fs::hard_link(path, &self.segment)?;
        sync_dir(beside(&self.segment))?;
        self.remove()
    }

    pub fn remove(self) -> Result<()> {
        for entry in fs::read_dir(&self.dir)? {
            remove_file(&entry?.path())?;
        }
        Ok(fs::remove_dir(&self.dir)?)
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}
