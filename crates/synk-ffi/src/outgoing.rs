//! Files and folders the phone sends from its transfer list.
//!
//! Kotlin describes each one (a URI, its size and modified time, its folder transfer); the
//! descriptor is opened only when the file starts streaming and closed when it ends, so a folder
//! of thousands of files holds at most a few descriptors at any moment.

use std::io;
use std::sync::{Arc, Mutex};

use synk_core::protocol::TransferGroup;
use synk_core::transfer::{OutgoingFile, Source};

use crate::lock;
use crate::storage::{ReadAt, Storage};

/// One file or directory to send.
pub struct OutItem {
    /// Chosen by Kotlin: a new one for every attempt, below 2^63.
    pub transfer_id: u64,
    pub directory: bool,
    /// A single image shared to Synk from another app: the PC also puts it on its clipboard.
    /// Kept with the job, so every attempt carries it.
    pub to_clipboard: bool,
    /// The same for every attempt at this file, so a retry resumes.
    pub file_key: [u8; 16],
    /// The file name, or for a folder member its `/`-separated path inside the folder.
    pub name: String,
    /// What `Storage::open_read` opens; unused for a directory.
    pub uri: String,
    pub size: u64,
    /// Milliseconds since the Unix epoch; 0 when unknown.
    pub mtime_ms: u64,
    pub group: Option<TransferGroup>,
}

impl OutItem {
    pub(crate) fn into_outgoing(self, storage: Arc<dyn Storage>) -> OutgoingFile {
        let item = if self.directory {
            OutgoingFile::directory(self.transfer_id, self.file_key, self.name, self.mtime_ms)
        } else {
            let source = LazySource {
                storage,
                uri: self.uri,
                size: self.size,
                mtime_ms: self.mtime_ms,
                open: Mutex::new(None),
            };
            let file = OutgoingFile::file(
                self.transfer_id,
                synk_core::protocol::TransferKind::File,
                self.file_key,
                self.name,
                Arc::new(source),
            );
            if self.to_clipboard {
                file.to_clipboard()
            } else {
                file
            }
        };
        match self.group {
            Some(group) => item.in_group(group),
            None => item,
        }
    }
}

/// A file opened on its first read and closed when the sender lets go of it.
struct LazySource {
    storage: Arc<dyn Storage>,
    uri: String,
    size: u64,
    mtime_ms: u64,
    open: Mutex<Option<Arc<dyn ReadAt>>>,
}

impl LazySource {
    fn reader(&self) -> io::Result<Arc<dyn ReadAt>> {
        let mut open = lock(&self.open);
        if let Some(reader) = open.as_ref() {
            return Ok(Arc::clone(reader));
        }
        let reader: Arc<dyn ReadAt> = Arc::from(self.storage.open_read(&self.uri)?);
        *open = Some(Arc::clone(&reader));
        drop(open);
        Ok(reader)
    }
}

impl Source for LazySource {
    fn size(&self) -> u64 {
        self.size
    }

    fn mtime_ms(&self) -> u64 {
        self.mtime_ms
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.reader()?.read_at(offset, buf)
    }
}
