//! What a send consists of: a file, or a folder walked into its directories and files.

use std::fs::{self, File, Metadata};
use std::io;
use std::os::windows::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use synk_core::transfer::Source;

/// A directory inside a folder being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScanDir {
    /// `/`-separated path inside the folder.
    pub rel: String,
    pub mtime_ms: u64,
}

/// A file being sent: the file itself, or a member of a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScanFile {
    /// `/`-separated path inside the folder; the file name for a single file.
    pub rel: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ms: u64,
}

/// One item the user asked to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scan {
    /// The file or folder name.
    pub name: String,
    pub folder: bool,
    /// The file's or folder's own modified time.
    pub mtime_ms: u64,
    pub dirs: Vec<ScanDir>,
    pub files: Vec<ScanFile>,
}

impl Scan {
    pub(crate) fn bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }
}

/// Look at `path`: a file, or a folder walked to the bottom. Links and junctions inside a folder
/// are skipped, so a loop cannot make the walk endless.
pub(crate) fn scan(path: &Path) -> io::Result<Scan> {
    let meta = fs::metadata(path)?;
    let name = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy())
        .into_owned();
    if !meta.is_dir() {
        return Ok(Scan {
            files: vec![ScanFile {
                rel: name.clone(),
                path: path.to_owned(),
                size: meta.len(),
                mtime_ms: mtime_ms(&meta),
            }],
            name,
            folder: false,
            mtime_ms: mtime_ms(&meta),
            dirs: Vec::new(),
        });
    }
    let mut scan = Scan {
        name,
        folder: true,
        mtime_ms: mtime_ms(&meta),
        dirs: Vec::new(),
        files: Vec::new(),
    };
    let mut pending = vec![(path.to_owned(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let mut entries: Vec<_> = fs::read_dir(&dir)?.flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if kind.is_dir() {
                scan.dirs.push(ScanDir {
                    rel: rel.clone(),
                    mtime_ms: mtime_ms(&meta),
                });
                pending.push((entry.path(), format!("{rel}/")));
            } else {
                scan.files.push(ScanFile {
                    rel,
                    path: entry.path(),
                    size: meta.len(),
                    mtime_ms: mtime_ms(&meta),
                });
            }
        }
    }
    scan.dirs.sort_by(|a, b| a.rel.cmp(&b.rel));
    scan.files.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok(scan)
}

fn mtime_ms(meta: &Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0))
}

/// A file to send that is opened only when its data is first read, so a folder of thousands of
/// files queued at once holds no handles. Size and time are the ones the scan saw.
pub(crate) struct LazyFile {
    path: PathBuf,
    size: u64,
    mtime_ms: u64,
    file: OnceLock<Result<File, io::ErrorKind>>,
}

impl LazyFile {
    pub(crate) fn new(file: &ScanFile) -> Self {
        Self {
            path: file.path.clone(),
            size: file.size,
            mtime_ms: file.mtime_ms,
            file: OnceLock::new(),
        }
    }
}

impl Source for LazyFile {
    fn size(&self) -> u64 {
        self.size
    }

    fn mtime_ms(&self) -> u64 {
        self.mtime_ms
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let file = self
            .file
            .get_or_init(|| File::open(&self.path).map_err(|err| err.kind()))
            .as_ref()
            .map_err(|kind| io::Error::from(*kind))?;
        file.seek_read(buf, offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_walked_with_relative_paths_and_empty_directories() {
        let dir = std::env::temp_dir().join(format!("synk-scan-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let top = dir.join("Album");
        fs::create_dir_all(top.join("b/c")).unwrap();
        fs::create_dir_all(top.join("empty")).unwrap();
        fs::write(top.join("a.txt"), b"12").unwrap();
        fs::write(top.join("b/c/d.jpg"), b"345").unwrap();

        let scan = scan(&top).unwrap();
        assert!(scan.folder);
        assert_eq!(scan.name, "Album");
        let dirs: Vec<&str> = scan.dirs.iter().map(|d| d.rel.as_str()).collect();
        assert_eq!(dirs, ["b", "b/c", "empty"]);
        let files: Vec<&str> = scan.files.iter().map(|f| f.rel.as_str()).collect();
        assert_eq!(files, ["a.txt", "b/c/d.jpg"]);
        assert_eq!(scan.bytes(), 5);

        let one = super::scan(&top.join("a.txt")).unwrap();
        assert!(!one.folder);
        assert_eq!((one.name.as_str(), one.files.len()), ("a.txt", 1));

        let lazy = LazyFile::new(&scan.files[1]);
        let mut buf = [0u8; 8];
        assert_eq!(lazy.read_at(1, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"45");
        let _ = fs::remove_dir_all(&dir);
    }
}
