use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;

/// Rotate log file once it reaches 2 MiB so logs stay lean and never bloat disk.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct RotatingFileWriter {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl RotatingFileWriter {
    pub fn new(path: PathBuf) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    fn open_append(&self) -> io::Result<File> {
        let _guard = self.lock.lock().unwrap();
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() >= MAX_LOG_BYTES {
                let prev = self.path.with_extension("log.prev");
                let _ = fs::rename(&self.path, prev);
            }
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
    }
}

pub struct FileGuardWriter {
    file: Option<File>,
}

impl Write for FileGuardWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.file {
            Some(f) => f.write(buf),
            None => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = FileGuardWriter;

    fn make_writer(&'a self) -> Self::Writer {
        FileGuardWriter {
            file: self.open_append().ok(),
        }
    }
}
