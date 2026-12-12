//! Where the phone saves what it receives and reads what it sends.
//!
//! On the phone this is Kotlin (`MediaStore` `Download/Synk` or a folder the user picked, through
//! `NativeFiles`); in tests it is a temp directory. Every location and URI is an opaque string the
//! implementation understands.

use std::fs::File;
use std::io;

/// The platform's file access. Called from the receiver thread, the commit pool and the blocking
/// threads that read files being sent, so it must be thread-safe.
pub trait Storage: Send + Sync {
    /// Bytes free where new files are saved; `None` when unknown.
    fn free_bytes(&self) -> Option<u64>;

    /// Create an empty, unpublished partial for a file that will be saved at `rel_path` (relative
    /// to the save root, `/`-separated) and return its location.
    fn create_partial(&self, rel_path: &str) -> io::Result<String>;

    /// Open the partial at `location` for positioned reads and writes, without truncating it.
    fn open_partial(&self, location: &str) -> io::Result<File>;

    fn delete_partial(&self, location: &str);

    /// Write all of `data` at `offset` of a partial `open_partial` returned. The default writes
    /// the descriptor directly.
    fn write_at(&self, file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
        write_all_at(file, offset, data)
    }

    /// Publish the complete partial at `location` as `rel_path`, under a free name (`name (2).ext`,
    /// then `(3)`, when taken), with modified time `mtime_ms` where the platform allows it (0: unknown).
    /// Returns where the file is now (a content URI on the phone).
    fn publish(&self, location: &str, rel_path: &str, mtime_ms: u64) -> io::Result<String>;

    /// Create the directory `rel_path` (and its parents), with modified time `mtime_ms` where the
    /// platform allows it.
    fn make_dir(&self, rel_path: &str, mtime_ms: u64) -> io::Result<()>;

    /// Whether anything exists at `rel_path`.
    fn exists(&self, rel_path: &str) -> bool;

    /// Open the file at `uri` for sending. Called when the file starts streaming, not before.
    fn open_read(&self, uri: &str) -> io::Result<Box<dyn ReadAt>>;
}

/// Positioned reads, safe from several threads at once.
pub trait ReadAt: Send + Sync {
    /// Read up to `buf.len()` bytes at `offset`; 0 at the end.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;
}

impl ReadAt for File {
    #[cfg(unix)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        std::os::unix::fs::FileExt::read_at(self, buf, offset)
    }

    #[cfg(windows)]
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        std::os::windows::fs::FileExt::seek_read(self, buf, offset)
    }
}

/// Write all of `data` at `offset`.
pub fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(file, data, offset)?;
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(file, data, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        data = &data[written..];
        offset += written as u64;
    }
    Ok(())
}
