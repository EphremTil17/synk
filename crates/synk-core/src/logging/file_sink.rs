use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tracing_subscriber::fmt::MakeWriter;

/// Rotate log file once it reaches 2 MiB so logs stay lean and never bloat disk.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Appends to one long-lived file handle and rotates `<name>` to `<name>.prev` once the tracked
/// size reaches the limit, so at most two files exist and no event costs a stat or an open.
struct Sink {
    path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    written: u64,
    #[cfg(test)]
    opens: usize,
}

impl Sink {
    fn open_append(&self) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
    }

    /// Opens the log for appending, recreating its directory once if it was deleted meanwhile.
    fn open(&mut self) -> io::Result<()> {
        let file = match self.open_append() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if let Some(parent) = self.path.parent() {
                    fs::create_dir_all(parent)?;
                }
                self.open_append()?
            }
            other => other?,
        };
        self.written = file.metadata()?.len();
        self.file = Some(file);
        #[cfg(test)]
        {
            self.opens += 1;
        }
        Ok(())
    }

    /// Moves the full log aside and reopens. When the rename fails the oversized file is kept
    /// and counted from zero, so the next attempt comes after another `max_bytes`.
    fn rotate(&mut self) -> io::Result<()> {
        self.file = None;
        let mut prev = self.path.clone().into_os_string();
        prev.push(".prev");
        let renamed = fs::rename(&self.path, prev).is_ok();
        self.open()?;
        if !renamed {
            self.written = 0;
        }
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        if self.file.is_none() {
            self.open()?;
        }
        if self.written >= self.max_bytes {
            self.rotate()?;
        }
        if let Some(file) = self.file.as_mut() {
            file.write_all(buf)?;
            self.written += buf.len() as u64;
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct RotatingFileWriter {
    sink: Arc<Mutex<Sink>>,
}

impl RotatingFileWriter {
    pub fn new(path: PathBuf) -> Self {
        Self::with_limit(path, MAX_LOG_BYTES)
    }

    fn with_limit(path: PathBuf, max_bytes: u64) -> Self {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Self {
            sink: Arc::new(Mutex::new(Sink {
                path,
                max_bytes,
                file: None,
                written: 0,
                #[cfg(test)]
                opens: 0,
            })),
        }
    }
}

/// Holds the sink lock for the duration of one event. A log line is never worth failing the
/// caller over, so write errors are swallowed.
pub struct FileGuardWriter<'a>(MutexGuard<'a, Sink>);

impl Write for FileGuardWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = self.0.write(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for RotatingFileWriter {
    type Writer = FileGuardWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        FileGuardWriter(self.sink.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_log(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("synk-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("nested").join("synk.log")
    }

    fn opens(writer: &RotatingFileWriter) -> usize {
        writer.sink.lock().unwrap().opens
    }

    fn emit(writer: &RotatingFileWriter, line: &[u8]) {
        writer.make_writer().write_all(line).unwrap();
    }

    #[test]
    fn ten_thousand_events_open_the_file_once() {
        let path = temp_log("opens");
        let writer = RotatingFileWriter::new(path.clone());
        for i in 0..10_000 {
            emit(&writer, format!("event {i}\n").as_bytes());
        }
        assert_eq!(opens(&writer), 1);
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 10_000);
        assert!(text.starts_with("event 0\n") && text.ends_with("event 9999\n"));
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn rotation_happens_past_the_limit_and_keeps_two_files() {
        let path = temp_log("rotate");
        let writer = RotatingFileWriter::with_limit(path.clone(), 1000);
        let line = [b'x'; 99];
        for _ in 0..25 {
            emit(&writer, &[&line[..], b"\n"].concat());
        }
        // 25 lines of 100 bytes with a 1000 byte limit: rotations after lines 10 and 20.
        assert_eq!(opens(&writer), 3);
        let current = fs::metadata(&path).unwrap().len();
        let prev = fs::metadata(path.with_extension("log.prev")).unwrap().len();
        assert_eq!((current, prev), (500, 1000));
        let files = fs::read_dir(path.parent().unwrap()).unwrap().count();
        assert_eq!(files, 2);
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_failing_rotation_does_not_reopen_on_every_event() {
        let path = temp_log("stuck");
        let blocker = path.with_extension("log.prev");
        fs::create_dir_all(blocker.join("keep")).unwrap();
        let writer = RotatingFileWriter::with_limit(path.clone(), 1000);
        let line = [&[b'x'; 99][..], b"\n"].concat();
        for _ in 0..25 {
            emit(&writer, &line);
        }
        // The first open plus one failed rotation per 1000 bytes, not one per event.
        assert_eq!(opens(&writer), 3);
        assert_eq!(fs::metadata(&path).unwrap().len(), 2500);
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn logging_resumes_after_the_directory_is_deleted() {
        let path = temp_log("deleted");
        let writer = RotatingFileWriter::new(path.clone());
        emit(&writer, b"before\n");
        let root = path.parent().unwrap().parent().unwrap();
        // Dropping the open handle first lets Windows remove the tree.
        writer.sink.lock().unwrap().file = None;
        fs::remove_dir_all(root).unwrap();
        emit(&writer, b"after\n");
        assert_eq!(fs::read(&path).unwrap(), b"after\n");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn existing_oversized_log_rotates_on_first_write() {
        let path = temp_log("seed");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'o'; 2000]).unwrap();
        let writer = RotatingFileWriter::with_limit(path.clone(), 1000);
        emit(&writer, b"fresh\n");
        assert_eq!(fs::read(&path).unwrap(), b"fresh\n");
        assert_eq!(
            fs::metadata(path.with_extension("log.prev")).unwrap().len(),
            2000
        );
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn a_poisoned_lock_does_not_stop_logging() {
        let path = temp_log("poison");
        let writer = RotatingFileWriter::new(path.clone());
        let clone = writer.clone();
        let _ = std::thread::spawn(move || {
            let _guard = clone.sink.lock().unwrap();
            panic!("poison the lock");
        })
        .join();
        emit(&writer, b"still works\n");
        assert_eq!(fs::read(&path).unwrap(), b"still works\n");
        let _ = fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }
}
