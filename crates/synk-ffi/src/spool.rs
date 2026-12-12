//! Sending a stream of unknown size, such as a pipe from a content provider. The offer states the
//! size up front, so the stream is first copied to a temp file under `<cacheDir>/outgoing/`, with
//! a clipboard image's size limit enforced while copying, and that file is then sent like any
//! regular one.
//!
//! A pipe can stall or never end, so the copy gives up when the session ends (checked at least once
//! a second, also while the source is silent) and when the source sends nothing for `IDLE_LIMIT`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use synk_core::protocol::TransferKind;
use synk_core::sanitize::MAX_CLIPBOARD_IMAGE_BYTES;
use synk_core::transfer::TransferState;
use tokio::sync::mpsc::OwnedPermit;
use tracing::debug;

use crate::engine::{Link, OutJob, OutMeta};
use crate::events::EventQueue;

const COPY_BUFFER: usize = 64 * 1024;
/// A source that delivers nothing for this long is given up on.
const IDLE_LIMIT: Duration = Duration::from_secs(30);
/// How long a read waits for data before the copy looks at the session again.
#[cfg(target_os = "android")]
const POLL_MS: i32 = 1000;

#[derive(Debug)]
enum SpoolError {
    TooLarge,
    Cancelled,
    Stalled,
    Io(io::Error),
}

impl From<io::Error> for SpoolError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

/// `file` as a source whose reads return `TimedOut` after a second without data instead of
/// blocking, so a silent pipe cannot hold the copy once the session is over.
#[cfg(target_os = "android")]
pub(crate) fn pollable(file: File) -> impl Read + Send + 'static {
    PollRead(file)
}

#[cfg(not(target_os = "android"))]
pub(crate) fn pollable(file: File) -> impl Read + Send + 'static {
    file
}

#[cfg(target_os = "android")]
struct PollRead(File);

#[cfg(target_os = "android")]
impl Read for PollRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;

        let mut entry = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `entry` is a valid `pollfd` and the count passed is 1, the one entry.
        match unsafe { libc::poll(&raw mut entry, 1, POLL_MS) } {
            0 => Err(io::ErrorKind::TimedOut.into()),
            ready if ready < 0 => Err(io::Error::last_os_error()),
            // Data, end of stream (hang-up) or an error: the read says which.
            _ => self.0.read(buf),
        }
    }
}

/// Spool `source` under `dir` and queue the result in the job slot `permit` holds, or report why
/// that is not possible. Runs on a blocking thread. `meta.id` is already registered as pending.
pub(crate) fn spool_and_queue(
    dir: &Path,
    events: &EventQueue,
    link: &Link,
    permit: OwnedPermit<OutJob>,
    meta: OutMeta,
    source: impl Read,
) {
    let limit = if meta.kind == TransferKind::ClipboardImage {
        MAX_CLIPBOARD_IMAGE_BYTES as u64
    } else {
        u64::MAX
    };
    // Teardown closes `pending` before it stops the runtime, so this also stops a copy that
    // the shutdown of the engine left behind; `closed` only turns true once the session tasks ran.
    let cancelled = || link.pending.is_closed() || link.closed.is_closed();
    let reason = match spool(dir, meta.id, source, limit, IDLE_LIMIT, cancelled) {
        Ok((file, total)) => {
            permit.send(OutJob {
                id: meta.id,
                kind: meta.kind,
                name: meta.name,
                file,
                total,
            });
            return;
        }
        // The session ended; its teardown reports the pending transfers (fail_pending).
        Err(SpoolError::Cancelled) => return,
        Err(SpoolError::TooLarge) => "size over limit",
        Err(SpoolError::Stalled) => "the source stopped sending data",
        Err(SpoolError::Io(err)) => {
            debug!(error = %err, "could not spool the source");
            "could not read the file"
        }
    };
    link.finish_transfer(
        events,
        meta.id,
        &TransferState::Failed(reason.into()),
        false,
    );
}

/// Copy `source` into a fresh temp file in `dir` and return it, rewound, with its length. The file is
/// unlinked as soon as it exists, so it is gone when the returned handle is dropped, however the
/// transfer ends (and was never left behind if this fails or the process dies).
///
/// A read that fails with `TimedOut` or `WouldBlock` means "no data yet": the copy checks
/// `cancelled` and goes on until `idle_limit` passes without a byte.
fn spool(
    dir: &Path,
    id: u64,
    mut source: impl Read,
    limit: u64,
    idle_limit: Duration,
    cancelled: impl Fn() -> bool,
) -> Result<(File, u64), SpoolError> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{id:016x}.spool"));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    fs::remove_file(&path)?;

    let mut buffer = vec![0u8; COPY_BUFFER];
    let mut total = 0u64;
    let mut last_data = Instant::now();
    loop {
        if cancelled() {
            return Err(SpoolError::Cancelled);
        }
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                if last_data.elapsed() >= idle_limit {
                    return Err(SpoolError::Stalled);
                }
                continue;
            }
            Err(err) => return Err(err.into()),
        };
        last_data = Instant::now();
        total += read as u64;
        if total > limit {
            return Err(SpoolError::TooLarge);
        }
        file.write_all(&buffer[..read])?;
    }
    file.seek(SeekFrom::Start(0))?;
    Ok((file, total))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Cursor;

    use super::*;
    use crate::engine::test_support::{test_link, TestLink};
    use crate::events::Event;

    const NO_IDLE_LIMIT: Duration = Duration::from_secs(60);

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("synk-ffi-spool-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn left_behind(dir: &Path) -> usize {
        fs::read_dir(dir).map_or(0, Iterator::count)
    }

    #[test]
    fn a_stream_is_copied_whole_and_leaves_no_temp_file() {
        let dir = temp_dir("copy");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (mut file, total) = spool(&dir, 7, Cursor::new(&data), 1 << 20, NO_IDLE_LIMIT, || {
            false
        })
        .unwrap();
        assert_eq!(total, data.len() as u64);
        let mut back = Vec::new();
        file.read_to_end(&mut back).unwrap();
        assert_eq!(back, data);
        assert_eq!(left_behind(&dir), 0, "the temp file is unlinked while open");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stream_over_the_limit_is_refused_and_leaves_nothing() {
        let dir = temp_dir("limit");
        let data = vec![1u8; 100_000];
        assert!(matches!(
            spool(&dir, 1, Cursor::new(&data), 99_999, NO_IDLE_LIMIT, || false),
            Err(SpoolError::TooLarge)
        ));
        assert!(
            spool(&dir, 2, Cursor::new(&data), 100_000, NO_IDLE_LIMIT, || {
                false
            })
            .is_ok()
        );
        assert_eq!(left_behind(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_spool_stops_and_leaves_nothing() {
        let dir = temp_dir("cancel");
        let data = vec![1u8; 100_000];
        assert!(matches!(
            spool(&dir, 3, Cursor::new(&data), 1 << 20, NO_IDLE_LIMIT, || true),
            Err(SpoolError::Cancelled)
        ));
        assert_eq!(left_behind(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pipe that always has more data, counting its reads.
    struct Endless<'a>(&'a Cell<u32>);

    impl Read for Endless<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.set(self.0.get() + 1);
            buf.fill(7);
            Ok(buf.len())
        }
    }

    #[test]
    fn a_pipe_that_never_ends_is_cancelled_between_reads() {
        let dir = temp_dir("endless");
        let reads = Cell::new(0u32);
        let result = spool(&dir, 4, Endless(&reads), u64::MAX, NO_IDLE_LIMIT, || {
            reads.get() >= 5
        });
        assert!(matches!(result, Err(SpoolError::Cancelled)), "{result:?}");
        assert_eq!(reads.get(), 5);
        assert_eq!(left_behind(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A pipe nobody writes to: every read gives up after a short wait, like `PollRead` does.
    struct Silent;

    impl Read for Silent {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(5));
            Err(io::ErrorKind::TimedOut.into())
        }
    }

    #[test]
    fn a_silent_pipe_is_cancelled_while_it_is_silent() {
        let dir = temp_dir("silent-cancel");
        let polls = Cell::new(0u32);
        let result = spool(&dir, 5, Silent, 1 << 20, NO_IDLE_LIMIT, || {
            polls.set(polls.get() + 1);
            polls.get() > 3
        });
        assert!(matches!(result, Err(SpoolError::Cancelled)), "{result:?}");
        assert_eq!(left_behind(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pipe_that_stays_silent_is_given_up_on_after_the_idle_limit() {
        let dir = temp_dir("silent-idle");
        let started = Instant::now();
        let result = spool(&dir, 6, Silent, 1 << 20, Duration::from_millis(60), || {
            false
        });
        assert!(matches!(result, Err(SpoolError::Stalled)), "{result:?}");
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert_eq!(left_behind(&dir), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn data_resets_the_idle_clock() {
        struct Trickle(u8);
        impl Read for Trickle {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(20));
                if self.0 == 0 {
                    return Ok(0);
                }
                self.0 -= 1;
                buf[0] = 1;
                Ok(1)
            }
        }
        let dir = temp_dir("trickle");
        let (_, total) = spool(
            &dir,
            8,
            Trickle(10),
            1 << 20,
            Duration::from_millis(60),
            || false,
        )
        .unwrap();
        assert_eq!(
            total, 10,
            "200 ms in total, though never 60 ms without data"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A real session over an in-memory pipe, with the job queue the transfer loop would read.
    struct Fixture {
        host: TestLink,
        events: EventQueue,
        dir: std::path::PathBuf,
        rt: tokio::runtime::Runtime,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            Self {
                host: test_link(rt.handle(), [1; 32], 4, 4),
                events: EventQueue::new(),
                dir: temp_dir(tag),
                rt,
            }
        }

        fn spool(&self, id: u64, kind: TransferKind, source: impl Read) {
            let link = &self.host.link;
            assert!(link.pending.register(id, "a.bin".into()));
            let permit = link.jobs.clone().try_reserve_owned().unwrap();
            let meta = OutMeta {
                id,
                kind,
                name: "a.bin".into(),
            };
            spool_and_queue(&self.dir, &self.events, link, permit, meta, source);
        }

        fn statuses(&self) -> Vec<Event> {
            self.events.push(Event::PairingResolved);
            let mut out = Vec::new();
            while let Some(event) = self.events.wait() {
                if event == Event::PairingResolved {
                    break;
                }
                out.push(event);
            }
            out
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn a_spooled_source_is_queued_with_its_real_size_and_reports_nothing() {
        let mut fx = Fixture::new("queue");
        let data = vec![9u8; 300_000];
        fx.spool(5, TransferKind::File, Cursor::new(&data));

        let mut job = fx.host.jobs.try_recv().expect("the job is queued");
        assert_eq!((job.id, job.total), (5, data.len() as u64));
        let mut body = Vec::new();
        job.file.read_to_end(&mut body).unwrap();
        assert_eq!(body, data);
        assert_eq!(left_behind(&fx.dir), 0);
        assert!(fx.statuses().is_empty(), "the verdict comes from the PC");
    }

    #[test]
    fn an_image_over_the_limit_gets_one_failed_status_and_no_job() {
        let mut fx = Fixture::new("image");
        let too_big = io::repeat(0).take(MAX_CLIPBOARD_IMAGE_BYTES as u64 + 1);
        fx.spool(6, TransferKind::ClipboardImage, too_big);

        assert!(fx.host.jobs.try_recv().is_err());
        assert_eq!(
            fx.statuses(),
            [Event::TransferStatus {
                transfer_id: 6,
                incoming: false,
                file_name: "a.bin".into(),
                state: "failed",
                reason: "size over limit".into(),
                by_peer: false,
                uri: String::new(),
            }]
        );
        assert_eq!(left_behind(&fx.dir), 0);
        assert!(
            fx.host.link.jobs.clone().try_reserve_owned().is_ok(),
            "the refused transfer gave its queue slot back"
        );
    }

    #[test]
    fn a_source_that_fails_midway_is_reported_and_leaves_nothing() {
        struct Broken(u8);
        impl Read for Broken {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("provider died"));
                }
                self.0 -= 1;
                buf[0] = 1;
                Ok(1)
            }
        }
        let fx = Fixture::new("broken");
        fx.spool(7, TransferKind::File, Broken(3));
        let statuses = fx.statuses();
        assert!(
            matches!(&statuses[..], [Event::TransferStatus { state: "failed", reason, .. }] if reason == "could not read the file"),
            "{statuses:?}"
        );
        assert_eq!(left_behind(&fx.dir), 0);
    }

    #[test]
    fn a_session_that_ended_while_spooling_queues_nothing_and_leaves_the_report_to_teardown() {
        let mut fx = Fixture::new("ended");
        assert!(fx.host.link.pending.register(8, "a.bin".into()));
        fx.host.link.closed.close();
        let mut closed = fx.host.link.closed.clone();
        fx.rt.block_on(closed.wait());
        let permit = fx.host.link.jobs.clone().try_reserve_owned().unwrap();

        spool_and_queue(
            &fx.dir,
            &fx.events,
            &fx.host.link,
            permit,
            OutMeta {
                id: 8,
                kind: TransferKind::File,
                name: "a.bin".into(),
            },
            Cursor::new(vec![0u8; 10]),
        );
        assert!(fx.host.jobs.try_recv().is_err());
        assert_eq!(fx.statuses(), []);
        assert_eq!(fx.host.link.pending.take(8).as_deref(), Some("a.bin"));
        assert_eq!(left_behind(&fx.dir), 0);
    }

    /// Engine shutdown drops the session tasks before the session reports its end, so only the
    /// registry that teardown closes synchronously can stop the copy.
    #[test]
    fn a_copy_stops_when_teardown_closes_the_registry_though_the_session_end_is_unpublished() {
        let mut fx = Fixture::new("registry");
        assert!(fx.host.link.pending.register(9, "a.bin".into()));
        assert_eq!(fx.host.link.pending.close().len(), 1);
        assert!(!fx.host.link.closed.is_closed());
        let permit = fx.host.link.jobs.clone().try_reserve_owned().unwrap();

        spool_and_queue(
            &fx.dir,
            &fx.events,
            &fx.host.link,
            permit,
            OutMeta {
                id: 9,
                kind: TransferKind::File,
                name: "a.bin".into(),
            },
            io::repeat(1),
        );
        assert!(fx.host.jobs.try_recv().is_err());
        assert_eq!(left_behind(&fx.dir), 0);
    }
}
