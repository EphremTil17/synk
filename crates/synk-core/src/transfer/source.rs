//! What a sender reads from.

use std::fs::File;
use std::io;
use std::time::UNIX_EPOCH;

/// A file (or buffer) being sent. Reads are positioned, so the prefix re-hash of a resume can run
/// on several threads at once. Called from blocking threads.
pub trait Source: Send + Sync {
    /// The bytes to send.
    fn size(&self) -> u64;
    /// Modified time in milliseconds since the Unix epoch; 0 when unknown.
    fn mtime_ms(&self) -> u64;
    /// Read up to `buf.len()` bytes at `offset`, like `pread`. Returns 0 at the end.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

/// A file on disk, with its size and modified time taken when it is opened.
pub struct FileSource {
    file: File,
    size: u64,
    mtime_ms: u64,
}

impl FileSource {
    /// A regular file, with its size and modified time from its metadata.
    pub fn new(file: File) -> io::Result<Self> {
        let size = file.metadata()?.len();
        Ok(Self::with_size(file, size))
    }

    /// A file whose size the caller knows (a descriptor whose metadata does not tell it). Reads
    /// must still be positioned, so `file` has to be a regular file.
    pub fn with_size(file: File, size: u64) -> Self {
        let mtime_ms = file
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0));
        Self {
            file,
            size,
            mtime_ms,
        }
    }
}

impl Source for FileSource {
    fn size(&self) -> u64 {
        self.size
    }

    fn mtime_ms(&self) -> u64 {
        self.mtime_ms
    }

    #[cfg(unix)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(&self.file, buf, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(&self.file, buf, offset)
    }
}

/// An in-memory payload, such as a clipboard image.
impl Source for Vec<u8> {
    fn size(&self) -> u64 {
        self.len() as u64
    }

    fn mtime_ms(&self) -> u64 {
        0
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(self.len());
        let n = buf.len().min(self.len() - start);
        buf[..n].copy_from_slice(&self[start..start + n]);
        Ok(n)
    }
}
