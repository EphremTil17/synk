//! An in-process "Windows host" built from `synk-core`, and a phone engine wired to it over loopback.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

use std::collections::HashSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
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
        rt.spawn(async move {
            let trusted = Arc::new(Mutex::new(HashSet::<[u8; 32]>::new()));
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
                tokio::spawn(async move {
                    let cfg = build_server_config(&identity, PeerTrustMode::PairingOnly).unwrap();
                    let Ok(mut stream) = accept_mtls(tcp, cfg).await else {
                        return;
                    };
                    if mode == Mode::StallBeforeHello {
                        std::future::pending::<()>().await;
                    }
                    let local = LocalInfo {
                        device_id: announced_id.lock().unwrap().clone(),
                        device_name,
                        udp_port: if mode == Mode::NoInputPort {
                            0
                        } else {
                            udp_port
                        },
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

/// A phone engine in a temp directory plus a pump thread that turns its blocking event wait into
/// something a test can poll with a timeout.
pub(crate) struct TestPhone {
    pub engine: Arc<Engine>,
    pub cache_dir: PathBuf,
    pub data_dir: PathBuf,
    root: PathBuf,
    events: std_mpsc::Receiver<Event>,
    pub seen: Vec<Event>,
}

impl TestPhone {
    pub(crate) fn start(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("synk-ffi-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cache_dir = root.join("cache");
        let data_dir = root.join("data");
        let engine = Arc::new(Engine::start(&data_dir, &cache_dir, "Test phone").unwrap());
        let (tx, events) = std_mpsc::channel();
        let pump = Arc::clone(&engine);
        std::thread::spawn(move || {
            while let Some(event) = pump.wait_next_event() {
                if tx.send(event).is_err() {
                    break;
                }
            }
        });
        Self {
            engine,
            cache_dir,
            data_dir,
            root,
            events,
            seen: Vec::new(),
        }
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
