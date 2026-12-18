//! An in-process "Windows host" built from `synk-core`, and a phone engine wired to it over loopback.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use synk_core::crypto::{build_server_config, DeviceIdentity, PeerTrustMode};
use synk_core::protocol::ControlFrame;
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, LocalInfo, PairingPrompt, Role, Session, SessionClosed,
};
use synk_core::transport::{accept_mtls, UdpInputReceiver};
use synk_ffi::engine::Engine;
use synk_ffi::events::Event;
use synk_ffi::storage::{ReadAt, Storage};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

pub(crate) const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Handshake, then run a normal session.
    Normal,
    /// Complete TLS, then never speak.
    StallBeforeHello,
    /// Handshake like a PC that could not bind its input socket: it announces UDP port 0.
    NoInputPort,
    /// Like a 0.4.0 PC: accept mTLS, read the phone's v4 Hello header, and close without answering.
    CloseAfterHelloHeader,
    /// Refuse automatic connects (features bit 0 clear) with `HostBusy("Pixel A")` and close.
    BusyAutomatic,
    /// Pair normally; close a known phone right after the handshake, before any frame, like a PC
    /// that removed the phone while its handshake was in flight.
    RefuseKnownAfterHandshake,
}

/// The host's end of one accepted session.
pub(crate) struct HostSession {
    pub hi: mpsc::Sender<ControlFrame>,
    pub bulk: mpsc::Sender<BulkItem>,
    pub incoming: mpsc::Receiver<ControlFrame>,
    pub closed: SessionClosed,
    pub outcome: HandshakeOutcome,
}

struct AutoApprove;

impl PairingPrompt for AutoApprove {
    fn confirm(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async { true })
    }
}

pub(crate) struct TestHost {
    pub rt: Runtime,
    pub control_port: u16,
    /// A TCP relay in front of `control_port`; setting `freeze` stops it forwarding in both
    /// directions while keeping both connections open, which is what a host that hangs looks like.
    pub proxy_port: u16,
    pub freeze: Arc<AtomicBool>,
    /// The device id the host announces in its Hello; a test can change it between connections.
    pub device_id: Arc<Mutex<String>>,
    /// Like a PC's pairing mode: while false, only phones in `trusted` get through TLS.
    pub pairing_open: Arc<AtomicBool>,
    /// The phones this host has pinned; a test can clear it to make the host forget them.
    pub trusted: Arc<Mutex<HashSet<[u8; 32]>>>,
    pub udp: UdpInputReceiver,
    sessions: Mutex<mpsc::UnboundedReceiver<HostSession>>,
}

impl TestHost {
    pub(crate) fn start(name: &str, mode: Mode) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let udp = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        udp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let control_port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::unbounded_channel();
        let identity = DeviceIdentity::generate(&format!("host-{name}")).unwrap();
        let device_name = name.to_owned();
        let device_id = Arc::new(Mutex::new(format!("host-{name}")));
        let announced_id = Arc::clone(&device_id);
        let pairing_open = Arc::new(AtomicBool::new(true));
        let trusted = Arc::new(Mutex::new(HashSet::<[u8; 32]>::new()));
        let (open, pinned) = (Arc::clone(&pairing_open), Arc::clone(&trusted));
        rt.spawn(async move {
            let (pairing_open, trusted) = (open, pinned);
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    return;
                };
                let (identity, trusted, tx, device_name, announced_id) = (
                    identity.clone(),
                    Arc::clone(&trusted),
                    tx.clone(),
                    device_name.clone(),
                    Arc::clone(&announced_id),
                );
                let trust_mode = if pairing_open.load(Ordering::Relaxed) {
                    PeerTrustMode::PairingOnly
                } else {
                    PeerTrustMode::Pinned(trusted.lock().unwrap().clone())
                };
                tokio::spawn(async move {
                    let cfg = build_server_config(&identity, trust_mode).unwrap();
                    let Ok(mut stream) = accept_mtls(tcp, cfg).await else {
                        return;
                    };
                    if mode == Mode::StallBeforeHello {
                        std::future::pending::<()>().await;
                    }
                    if mode == Mode::CloseAfterHelloHeader {
                        let _ = stream.recv().await;
                        return;
                    }
                    let local = LocalInfo {
                        device_id: announced_id.lock().unwrap().clone(),
                        device_name,
                        udp_port: if mode == Mode::NoInputPort {
                            0
                        } else {
                            udp_port
                        },
                        features: 0,
                    };
                    let knows = trusted.lock().unwrap().contains(&stream.peer_fingerprint());
                    let Ok(outcome) = handshake(
                        &mut stream,
                        Role::Host,
                        &local,
                        knows,
                        identity.fingerprint_sha256,
                        &AutoApprove,
                    )
                    .await
                    else {
                        return;
                    };
                    if outcome.paired_now {
                        trusted.lock().unwrap().insert(outcome.peer_fp);
                    } else if mode == Mode::RefuseKnownAfterHandshake {
                        let _ = stream.shutdown().await;
                        return;
                    }
                    if mode == Mode::BusyAutomatic
                        && (outcome.peer_features & synk_core::protocol::FEATURE_USER_INITIATED)
                            == 0
                    {
                        let _ = stream
                            .send(&ControlFrame::HostBusy {
                                peer_name: "Pixel A".into(),
                            })
                            .await;
                        let _ = stream.shutdown().await;
                        return;
                    }
                    let (reader, writer) = stream.into_split();
                    let handles = Session::start(reader, writer);
                    let _ = tx.send(HostSession {
                        hi: handles.hi,
                        bulk: handles.bulk,
                        incoming: handles.incoming,
                        closed: handles.closed,
                        outcome,
                    });
                });
            }
        });
        let freeze = Arc::new(AtomicBool::new(false));
        let proxy = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        let frozen = Arc::clone(&freeze);
        rt.spawn(async move {
            while let Ok((client, _)) = proxy.accept().await {
                let Ok(server) = TcpStream::connect(("127.0.0.1", control_port)).await else {
                    continue;
                };
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                tokio::spawn(relay(client_read, server_write, Arc::clone(&frozen)));
                tokio::spawn(relay(server_read, client_write, Arc::clone(&frozen)));
            }
        });
        Self {
            rt,
            control_port,
            proxy_port,
            freeze,
            device_id,
            pairing_open,
            trusted,
            udp,
            sessions: Mutex::new(rx),
        }
    }

    /// The next session a phone established with this host.
    pub(crate) fn accept_session(&self) -> HostSession {
        let mut sessions = self.sessions.lock().unwrap();
        self.rt
            .block_on(async { tokio::time::timeout(WAIT, sessions.recv()).await })
            .expect("no session reached the host in time")
            .expect("host stopped")
    }
}

async fn relay(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, frozen: Arc<AtomicBool>) {
    let mut buf = [0u8; 4096];
    while let Ok(n @ 1..) = from.read(&mut buf).await {
        // Bytes read before the freeze are held back too, so nothing gets through afterwards.
        while frozen.load(Ordering::Relaxed) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if to.write_all(&buf[..n]).await.is_err() {
            return;
        }
    }
}

/// What the engine asked of a `DirStorage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Call {
    Create(String),
    Publish { rel_path: String, mtime_ms: u64 },
    MakeDir { rel_path: String, mtime_ms: u64 },
    Delete(String),
}

/// The phone's storage over a temp directory: partials under `.partials/`, published files at
/// their relative path under `root` (`name (2).ext` when taken). It logs every call, can pretend
/// to have little free space (a fixed amount, or a capacity that what it holds uses up), can fail
/// every publish, and counts the files being read for sending.
pub(crate) struct DirStorage {
    pub root: PathBuf,
    pub calls: Mutex<Vec<Call>>,
    pub free: Mutex<Option<u64>>,
    pub capacity: Mutex<Option<u64>>,
    pub fail_publish: AtomicBool,
    /// Each write to a partial takes 100 ms, like a disk that cannot keep up.
    pub slow_writes: AtomicBool,
    next: AtomicU64,
    pub reading: Arc<AtomicUsize>,
    pub most_reading: Arc<AtomicUsize>,
}

impl DirStorage {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            calls: Mutex::new(Vec::new()),
            free: Mutex::new(None),
            capacity: Mutex::new(None),
            fail_publish: AtomicBool::new(false),
            slow_writes: AtomicBool::new(false),
            next: AtomicU64::new(0),
            reading: Arc::default(),
            most_reading: Arc::default(),
        }
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn log(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    /// The partials directory, where every unpublished file lives.
    pub(crate) fn partials(&self) -> PathBuf {
        self.root.join(".partials")
    }

    fn at(&self, rel_path: &str) -> PathBuf {
        rel_path
            .split('/')
            .fold(self.root.clone(), |path, part| path.join(part))
    }
}

/// Bytes in the files under `dir`, asking each file (a directory listing lags behind an open file
/// on Windows).
fn used(dir: &Path) -> u64 {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    used(&path)
                } else {
                    std::fs::metadata(&path).map_or(0, |meta| meta.len())
                }
            })
            .sum()
    })
}

/// The first of `path`, `name (2).ext`, `name (3).ext`, ... that does not exist.
fn free_path(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_owned();
    }
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    let ext = path
        .extension()
        .map_or_else(String::new, |e| format!(".{}", e.to_string_lossy()));
    (2..10_000)
        .map(|n| path.with_file_name(format!("{stem} ({n}){ext}")))
        .find(|candidate| !candidate.exists())
        .unwrap()
}

impl Storage for DirStorage {
    fn free_bytes(&self) -> Option<u64> {
        let capacity = *self.capacity.lock().unwrap();
        self.free
            .lock()
            .unwrap()
            .or_else(|| capacity.map(|capacity| capacity.saturating_sub(used(&self.root))))
    }

    fn create_partial(&self, rel_path: &str) -> io::Result<String> {
        self.log(Call::Create(rel_path.to_owned()));
        std::fs::create_dir_all(self.partials())?;
        let n = self.next.fetch_add(1, Ordering::SeqCst);
        let path = self.partials().join(format!("{n}.part"));
        File::create(&path)?;
        Ok(path.to_string_lossy().into_owned())
    }

    fn open_partial(&self, location: &str) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(location)
    }

    fn write_at(&self, file: &File, offset: u64, data: &[u8]) -> io::Result<()> {
        if self.slow_writes.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
        synk_ffi::storage::write_all_at(file, offset, data)
    }

    fn delete_partial(&self, location: &str) {
        self.log(Call::Delete(location.to_owned()));
        let _ = std::fs::remove_file(location);
    }

    fn publish(&self, location: &str, rel_path: &str, mtime_ms: u64) -> io::Result<String> {
        self.log(Call::Publish {
            rel_path: rel_path.to_owned(),
            mtime_ms,
        });
        if self.fail_publish.load(Ordering::SeqCst) {
            return Err(io::Error::other("publish refused"));
        }
        let target = free_path(&self.at(rel_path));
        std::fs::create_dir_all(target.parent().unwrap())?;
        std::fs::rename(location, &target)?;
        Ok(target.to_string_lossy().into_owned())
    }

    fn make_dir(&self, rel_path: &str, mtime_ms: u64) -> io::Result<()> {
        self.log(Call::MakeDir {
            rel_path: rel_path.to_owned(),
            mtime_ms,
        });
        std::fs::create_dir_all(self.at(rel_path))
    }

    fn exists(&self, rel_path: &str) -> bool {
        self.at(rel_path).exists()
    }

    fn open_read(&self, uri: &str) -> io::Result<Box<dyn ReadAt>> {
        let file = File::open(uri)?;
        let now = self.reading.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_reading.fetch_max(now, Ordering::SeqCst);
        Ok(Box::new(Counted {
            file,
            reading: Arc::clone(&self.reading),
        }))
    }
}

/// A file being read for sending; it counts itself out when closed.
struct Counted {
    file: File,
    reading: Arc<AtomicUsize>,
}

impl ReadAt for Counted {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read_at(offset, buf)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.reading.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A phone engine in a temp directory plus a pump thread that turns its blocking event wait into
/// something a test can poll with a timeout. Files go to a `DirStorage` under `<root>/files`.
pub(crate) struct TestPhone {
    pub engine: Arc<Engine>,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
    pub storage: Arc<DirStorage>,
    pub root: PathBuf,
    events: std_mpsc::Receiver<Event>,
    pub seen: Vec<Event>,
}

impl TestPhone {
    pub(crate) fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("synk-ffi-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_dir = root.join("cache");
        let data_dir = root.join("data");
        let storage = Arc::new(DirStorage::new(root.join("files")));
        let (engine, events) = Self::boot(&data_dir, &cache_dir, &storage);
        Self {
            engine,
            cache_dir,
            data_dir,
            storage,
            root,
            events,
            seen: Vec::new(),
        }
    }

    /// An engine over these directories and storage, with a thread pumping its events.
    fn boot(
        data_dir: &Path,
        cache_dir: &Path,
        storage: &Arc<DirStorage>,
    ) -> (Arc<Engine>, std_mpsc::Receiver<Event>) {
        let engine = Arc::new(Engine::start(data_dir, cache_dir, "Test phone").unwrap());
        engine.set_storage(Arc::clone(storage) as Arc<dyn Storage>);
        let (tx, events) = std_mpsc::channel();
        let pump = Arc::clone(&engine);
        std::thread::spawn(move || {
            while let Some(event) = pump.wait_next_event() {
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
        (engine, events)
    }

    /// Stop the engine and start a new one over the same data and files, as an app restart does.
    pub(crate) fn restart(&mut self) {
        self.engine.shutdown();
        let (engine, events) = Self::boot(&self.data_dir, &self.cache_dir, &self.storage);
        self.engine = engine;
        self.events = events;
    }

    /// Wait up to `timeout` for the first event satisfying `pred`; earlier events are kept in `seen`.
    pub(crate) fn try_wait_for(
        &mut self,
        timeout: Duration,
        mut pred: impl FnMut(&Event) -> bool,
    ) -> Option<Event> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let event = self.events.recv_timeout(left).ok()?;
            self.seen.push(event.clone());
            if pred(&event) {
                return Some(event);
            }
        }
    }

    pub(crate) fn wait_for(&mut self, pred: impl FnMut(&Event) -> bool) -> Event {
        match self.try_wait_for(WAIT, pred) {
            Some(event) => event,
            None => panic!("timed out; events seen: {:#?}", self.seen),
        }
    }

    /// Connect in pairing mode, approve the prompt, and wait for `Connected`.
    pub(crate) fn pair_and_connect(&mut self, host: &TestHost) {
        self.engine.connect("127.0.0.1", host.control_port, true);
        self.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));
        self.engine.respond_pairing(true);
        self.wait_for(|e| matches!(e, Event::Connected { .. }));
    }
}

impl Drop for TestPhone {
    fn drop(&mut self) {
        self.engine.shutdown();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}
