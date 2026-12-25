//! Reads what a build indexes: plain files, and samples stored as zstd.

use std::fs::{File, Metadata};
use std::io::{self, BufReader, Error, ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// One file of a build: its catalog id, its path, and how it is kept.
pub type Input = (u64, PathBuf, Form);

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

/// Puts the name of an input in front of an error: its path, and the range
/// of a pack.
pub(crate) fn named(path: &Path, form: Form) -> impl Fn(io::Error) -> io::Error + '_ {
    move |error| {
        let range = match form {
            Form::Pack { offset, len } => format!("@{offset}+{len}"),
            _ => String::new(),
        };
        Error::new(error.kind(), format!("{}{range}: {error}", path.display()))
    }
}

/// An open input.
pub(crate) enum Source {
    /// A file, what it was when it was opened, and the bytes read of it.
    Raw(File, Metadata, u64),
    Stored(Stored),
}

impl Source {
    pub fn open(path: &Path, form: Form) -> io::Result<Self> {
        let file = File::open(path)?;
        let (start, len) = match form {
            Form::Raw => {
                let metadata = file.metadata()?;
                return Ok(Self::Raw(file, metadata, 0));
            }
            Form::Zstd => (0, file.metadata()?.len()),
            Form::Pack { offset, len } => (offset, len),
        };
        let window = Window { file, start, len, at: 0 };
        Ok(Self::Stored(Stored { frame: next_frame(window, 0)? }))
    }

    /// Reads on until `buffer` is full or the content ends. Returns the bytes
    /// read and whether that was the end; an end just behind a full buffer
    /// may show only in the next call. A file that is no longer what it was
    /// when it was opened is an error.
    pub fn fill(&mut self, buffer: &mut [u8]) -> io::Result<(usize, bool)> {
        let mut filled = 0;
        while filled < buffer.len() {
            let rest = &mut buffer[filled..];
            let read = match self {
                Self::Raw(file, ..) => file.read(rest),
                Self::Stored(stored) => stored.read(rest),
            };
            let read = match read {
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                read => read?,
            };
            filled += read;
            if self.at_end(read)? {
                return Ok((filled, true));
            }
        }
        Ok((filled, false))
    }

    /// Whether the content ends after another `read` bytes.
    fn at_end(&mut self, read: usize) -> io::Result<bool> {
        let Self::Raw(file, before, at) = self else {
            return Ok(read == 0);
        };
        *at += read as u64;
        // The length spares small files a read that finds nothing.
        if read > 0 && !(before.is_file() && *at >= before.len()) {
            return Ok(false);
        }
        let now = file.metadata()?;
        let times = |of: &Metadata| (of.mtime(), of.mtime_nsec(), of.ctime(), of.ctime_nsec());
        let same = now.len() == before.len() && times(&now) == times(before);
        if before.is_file() && !(same && *at == before.len()) {
            return Err(Error::other("the file changed during the build"));
        }
        Ok(true)
    }
}

/// A stored sample, read a frame at a time. Every frame must carry a
/// checksum; a damaged, cut short or unchecked frame is an error, never a
/// shorter file.
pub(crate) struct Stored {
    frame: Option<zstd::Decoder<'static, BufReader<Window>>>,
}

/// `len` bytes of `file` from `start`, read with pread: a frame that runs
/// past the end is cut short.
struct Window {
    file: File,
    start: u64,
    len: u64,
    at: u64,
}

impl Read for Window {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
) -> io::Result<Option<zstd::Decoder<'static, BufReader<Window>>>> {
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

impl Read for Stored {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
