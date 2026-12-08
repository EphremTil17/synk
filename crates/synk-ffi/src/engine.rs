//! Pure-Rust mobile engine powering the Android `aa.synk` client.
//!
//! Keeps all crypto, protocol framing, LAN discovery, and zero-allocation UDP mouse
//! transmission in shared Rust so Android and Windows can never drift out of sync.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};
use synk_core::config::defaults::{generate_device_id, DEFAULT_DISCOVERY_PORT};
use synk_core::crypto::{
    build_client_config, derive_pairing_code, DeviceIdentity, PeerTrustMode, UdpCipher,
    UdpSessionKey,
};
use synk_core::discovery::DiscoverySocket;
use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::{
    ClipboardImageFrame, ClipboardTextFrame, ControlFrame, FileChunkFrame, FileCompleteFrame,
    FileOfferFrame, InputDatagram, KeyEventFrame, MouseButtonAction, MouseButtonFrame,
    INPUT_DATAGRAM_WIRE_LEN,
};
use synk_core::sanitize::{sanitize_clipboard_image, sanitize_clipboard_text, sanitize_filename};
use synk_core::transport::connect_mtls;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::events::MobileEvent;
use crate::trust::{HostTrustStore, TrustedHost};

const MAX_EVENT_QUEUE: usize = 128;
const FILE_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredHost {
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
    pub control_port: u16,
    pub is_trusted: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MobileSnapshot {
    pub device_id: String,
    pub device_name: String,
    pub connected_host: Option<String>,
    pub connected_ip: Option<String>,
    pub discovered_hosts: Vec<DiscoveredHost>,
    pub trusted_hosts: Vec<TrustedHost>,
}

/// Zero-allocation synchronous UDP fast sender called directly from Android's touch thread.
struct UdpFastSender {
    socket: StdUdpSocket,
    target: SocketAddr,
    cipher: UdpCipher,
    next_seq: AtomicU64,
    epoch: Instant,
}

impl UdpFastSender {
    fn new(target: SocketAddr, key: &UdpSessionKey) -> SynkResult<Self> {
        let socket = StdUdpSocket::bind("0.0.0.0:0")?;
        socket.set_nonblocking(true)?;
        Ok(Self {
            socket,
            target,
            cipher: UdpCipher::new(key),
            next_seq: AtomicU64::new(1),
            epoch: Instant::now(),
        })
    }

    fn send_delta(&self, dx: i16, dy: i16, scroll_x: i16, scroll_y: i16) -> bool {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let timestamp_us = self.epoch.elapsed().as_micros() as u64;
        let pkt = InputDatagram {
            timestamp_us,
            dx,
            dy,
            scroll_x,
            scroll_y,
            flags: 0,
        };
        let plain = pkt.to_bytes();
        let mut wire = [0u8; INPUT_DATAGRAM_WIRE_LEN];
        match self.cipher.seal_into(seq, &plain, &mut wire) {
            Ok(len) => self.socket.send_to(&wire[..len], self.target).is_ok(),
            Err(_) => false,
        }
    }
}

pub struct MobileEngine {
    runtime: Runtime,
    device_id: String,
    device_name: String,
    identity: DeviceIdentity,
    trust_store: RwLock<HostTrustStore>,
    discovered: RwLock<HashMap<String, DiscoveredHost>>,
    events: Mutex<VecDeque<MobileEvent>>,
    event_cv: Condvar,
    connected_info: RwLock<Option<(String, String)>>,
    udp_fast: RwLock<Option<UdpFastSender>>,
    control_tx: RwLock<Option<mpsc::UnboundedSender<ControlFrame>>>,
    pairing_responder: Mutex<Option<oneshot::Sender<bool>>>,
    next_transfer_id: AtomicU64,
    ping_epoch: Instant,
}

impl MobileEngine {
    /// Initialize the persistent Rust engine inside Android's private `filesDir`.
    pub fn start(data_dir: PathBuf, device_name: String) -> SynkResult<Arc<Self>> {
        std::fs::create_dir_all(&data_dir)?;

        let id_file = data_dir.join("device_id.txt");
        let device_id = if id_file.exists() {
            std::fs::read_to_string(&id_file)?.trim().to_string()
        } else {
            let fresh = generate_device_id();
            std::fs::write(&id_file, &fresh)?;
            fresh
        };

        let identity = DeviceIdentity::load_or_create(&data_dir.join("identity"), &device_id)?;
        let trust_store = HostTrustStore::load_or_create(data_dir.join("trusted_hosts.toml"))?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|err| SynkError::Transport(format!("failed to start Tokio runtime: {err}")))?;

        let engine = Arc::new(Self {
            runtime,
            device_id,
            device_name,
            identity,
            trust_store: RwLock::new(trust_store),
            discovered: RwLock::new(HashMap::new()),
            events: Mutex::new(VecDeque::with_capacity(MAX_EVENT_QUEUE)),
            event_cv: Condvar::new(),
            connected_info: RwLock::new(None),
            udp_fast: RwLock::new(None),
            control_tx: RwLock::new(None),
            pairing_responder: Mutex::new(None),
            next_transfer_id: AtomicU64::new(1),
            ping_epoch: Instant::now(),
        });

        let disc_engine = Arc::clone(&engine);
        engine.runtime.spawn(async move {
            run_discovery_listener(disc_engine).await;
        });

        info!("Synk MobileEngine initialized");
        Ok(engine)
    }

    pub fn snapshot(&self) -> MobileSnapshot {
        let trusted_hosts = self.trust_store.read().unwrap().list();
        let trusted_ids: std::collections::HashSet<&str> =
            trusted_hosts.iter().map(|h| h.device_id.as_str()).collect();

        let mut discovered_hosts: Vec<DiscoveredHost> = self
            .discovered
            .read()
            .unwrap()
            .values()
            .cloned()
            .map(|mut h| {
                h.is_trusted = trusted_ids.contains(h.device_id.as_str());
                h
            })
            .collect();
        discovered_hosts.sort_by(|a, b| a.device_name.cmp(&b.device_name));

        let (connected_host, connected_ip) = match self.connected_info.read().unwrap().as_ref() {
            Some((name, ip)) => (Some(name.clone()), Some(ip.clone())),
            None => (None, None),
        };

        MobileSnapshot {
            device_id: self.device_id.clone(),
            device_name: self.device_name.clone(),
            connected_host,
            connected_ip,
            discovered_hosts,
            trusted_hosts,
        }
    }

    pub fn drain_events(&self) -> Vec<MobileEvent> {
        let mut queue = self.events.lock().unwrap();
        queue.drain(..).collect()
    }

    /// Block with 0% CPU until the next real `MobileEvent` is pushed (event-driven, zero polling).
    pub fn wait_next_event(&self) -> MobileEvent {
        let mut queue = self.events.lock().unwrap();
        loop {
            if let Some(ev) = queue.pop_front() {
                return ev;
            }
            queue = self.event_cv.wait(queue).unwrap();
        }
    }

    /// Initiate an encrypted mTLS 1.3 connection (or TOFU pairing) to a Windows host.
    pub fn connect(self: &Arc<Self>, ip: String, control_port: u16, pairing_mode: bool) {
        let engine = Arc::clone(self);
        self.runtime.spawn(async move {
            if let Err(err) = run_host_session(Arc::clone(&engine), ip, control_port, pairing_mode).await
            {
                let raw_msg = err.to_string();
                warn!(error = %raw_msg, pairing_mode, "host session ended with error");
                let user_msg = if raw_msg.contains("HandshakeFailure") || raw_msg.contains("handshake") {
                    format!(
                        "Handshake rejected by Windows PC — confirm 'Allow new device pairing' is ON in Synk Windows. ({raw_msg})"
                    )
                } else {
                    raw_msg
                };
                engine.push_event(MobileEvent::Error { message: user_msg });
            }
        });
    }

    /// Approve or reject the currently displayed 6-digit SAS pairing code.
    pub fn respond_pairing(&self, approve: bool) {
        if let Some(tx) = self.pairing_responder.lock().unwrap().take() {
            let _ = tx.send(approve);
        }
    }

    pub fn disconnect(&self) {
        *self.udp_fast.write().unwrap() = None;
        *self.control_tx.write().unwrap() = None;
        *self.connected_info.write().unwrap() = None;
    }

    pub fn forget_host(&self, device_id: &str) -> SynkResult<()> {
        self.trust_store.write().unwrap().remove_host(device_id)
    }

    /// Hot path called directly from Android's `MotionEvent` listener (zero heap allocation).
    pub fn send_pointer_delta(&self, dx: i16, dy: i16, scroll_x: i16, scroll_y: i16) -> bool {
        if let Ok(guard) = self.udp_fast.read() {
            if let Some(sender) = guard.as_ref() {
                return sender.send_delta(dx, dy, scroll_x, scroll_y);
            }
        }
        false
    }

    pub fn send_mouse_button(&self, action_code: u8) -> bool {
        let action = match action_code {
            1 => MouseButtonAction::LeftDown,
            2 => MouseButtonAction::LeftUp,
            3 => MouseButtonAction::RightDown,
            4 => MouseButtonAction::RightUp,
            5 => MouseButtonAction::MiddleDown,
            6 => MouseButtonAction::MiddleUp,
            _ => return false,
        };
        self.send_control(ControlFrame::MouseButton(MouseButtonFrame { action }))
    }

    pub fn send_key_text(&self, text: String) -> bool {
        self.send_control(ControlFrame::KeyEvent(KeyEventFrame {
            text,
            virtual_key: 0,
            is_down: true,
        }))
    }

    pub fn send_virtual_key(&self, virtual_key: u16, is_down: bool) -> bool {
        self.send_control(ControlFrame::KeyEvent(KeyEventFrame {
            text: String::new(),
            virtual_key,
            is_down,
        }))
    }

    pub fn send_clipboard_text(&self, text: String, is_otp: bool) -> SynkResult<()> {
        let clean = sanitize_clipboard_text(&text)?;
        if !self.send_control(ControlFrame::ClipboardText(ClipboardTextFrame {
            text: clean,
            is_otp,
        })) {
            return Err(SynkError::Transport("not connected to Windows host".to_string()));
        }
        Ok(())
    }

    pub fn send_clipboard_image(&self, raw_bytes: &[u8]) -> SynkResult<()> {
        let clean = sanitize_clipboard_image(raw_bytes, 25 * 1024 * 1024)?;
        if !self.send_control(ControlFrame::ClipboardImage(ClipboardImageFrame {
            mime_type: "image/png".to_string(),
            bytes: clean.png_bytes,
        })) {
            return Err(SynkError::Transport("not connected to Windows host".to_string()));
        }
        Ok(())
    }

    pub fn send_file_bytes(&self, raw_file_name: &str, bytes: &[u8]) -> SynkResult<()> {
        let safe_name = sanitize_filename(raw_file_name)?;
        let sha256: [u8; 32] = Sha256::digest(bytes).into();
        let transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed);

        if !self.send_control(ControlFrame::FileOffer(FileOfferFrame {
            transfer_id,
            file_name: safe_name,
            total_bytes: bytes.len() as u64,
            sha256,
        })) {
            return Err(SynkError::Transport("not connected to Windows host".to_string()));
        }

        let mut offset: u64 = 0;
        for chunk in bytes.chunks(FILE_CHUNK_BYTES) {
            if !self.send_control(ControlFrame::FileChunk(FileChunkFrame {
                transfer_id,
                offset,
                data: chunk.to_vec(),
            })) {
                return Err(SynkError::Transport("connection dropped during file transfer".to_string()));
            }
            offset += chunk.len() as u64;
        }

        self.send_control(ControlFrame::FileComplete(FileCompleteFrame {
            transfer_id,
            verified: true,
        }));
        Ok(())
    }

    pub fn send_ping(&self) -> bool {
        let timestamp_us = self.ping_epoch.elapsed().as_micros() as u64;
        self.send_control(ControlFrame::Ping { timestamp_us })
    }

    fn send_control(&self, frame: ControlFrame) -> bool {
        if let Ok(guard) = self.control_tx.read() {
            if let Some(tx) = guard.as_ref() {
                return tx.send(frame).is_ok();
            }
        }
        false
    }

    fn push_event(&self, event: MobileEvent) {
        let mut queue = self.events.lock().unwrap();
        if queue.len() >= MAX_EVENT_QUEUE {
            queue.pop_front();
        }
        queue.push_back(event);
        self.event_cv.notify_one();
    }
}

async fn run_discovery_listener(engine: Arc<MobileEngine>) {
    let socket = match DiscoverySocket::bind(DEFAULT_DISCOVERY_PORT) {
        Ok(s) => s,
        Err(err) => {
            warn!(error = %err, "Android LAN discovery UDP bind failed (check ACCESS_LOCAL_NETWORK)");
            return;
        }
    };

    info!(port = DEFAULT_DISCOVERY_PORT, "listening for Windows Synk LAN beacons");

    loop {
        match socket.recv_next().await {
            Ok(ann) => {
                if ann.beacon.device_id == engine.device_id {
                    continue;
                }
                let entry = DiscoveredHost {
                    device_id: ann.beacon.device_id.clone(),
                    device_name: ann.beacon.device_name.clone(),
                    ip: ann.source_ip.to_string(),
                    control_port: ann.beacon.control_port,
                    is_trusted: false,
                };
                let changed = {
                    let mut map = engine.discovered.write().unwrap();
                    let prev = map.get(&ann.beacon.device_id);
                    let is_new = prev.is_none_or(|p| {
                        p.ip != entry.ip
                            || p.device_name != entry.device_name
                            || p.control_port != entry.control_port
                    });
                    map.insert(ann.beacon.device_id.clone(), entry.clone());
                    is_new
                };
                if changed {
                    engine.push_event(MobileEvent::HostDiscovered {
                        device_id: entry.device_id,
                        device_name: entry.device_name,
                        ip: entry.ip,
                    });
                }
            }
            Err(err) => {
                debug!(error = %err, "ignored malformed LAN discovery packet");
            }
        }
    }
}

async fn run_host_session(
    engine: Arc<MobileEngine>,
    ip_str: String,
    control_port: u16,
    pairing_mode: bool,
) -> SynkResult<()> {
    let ip: IpAddr = ip_str
        .parse()
        .map_err(|_| SynkError::Transport(format!("invalid host IP: {ip_str}")))?;
    let addr = SocketAddr::new(ip, control_port);

    let trust_mode = if pairing_mode {
        PeerTrustMode::PairingOnly
    } else {
        PeerTrustMode::Pinned(engine.trust_store.read().unwrap().fingerprint_set())
    };
    let client_cfg = build_client_config(&engine.identity, trust_mode)?;
    let mut peer = connect_mtls(addr, client_cfg).await?;
    let host_fp = peer.peer_fingerprint();

    // Send our Hello first, then read Windows host's Hello.
    peer.send(&ControlFrame::Hello {
        device_id: engine.device_id.clone(),
        device_name: engine.device_name.clone(),
        udp_port: 0,
    })
    .await?;

    let (host_id, host_name, udp_port) = match peer.recv().await? {
        ControlFrame::Hello {
            device_id,
            device_name,
            udp_port,
        } => (device_id, device_name, udp_port),
        other => {
            return Err(SynkError::Protocol(format!(
                "expected Hello from host, got {other:?}"
            )))
        }
    };

    let already_trusted = engine
        .trust_store
        .read()
        .unwrap()
        .fingerprint_set()
        .contains(&host_fp);

    if !already_trusted {
        let sas_code = derive_pairing_code(&engine.identity.fingerprint_sha256, &host_fp);
        let fp_hex = hex::encode(host_fp);
        let (tx, rx) = oneshot::channel();
        *engine.pairing_responder.lock().unwrap() = Some(tx);

        engine.push_event(MobileEvent::PairingPrompt {
            host_name: host_name.clone(),
            sas_code,
            fingerprint_short: fp_hex[..12].to_string(),
        });

        let host_decision = match peer.recv().await? {
            ControlFrame::PairConfirm { accepted } => accepted,
            _ => false,
        };
        let local_decision = tokio::time::timeout(Duration::from_secs(60), rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or(false);

        let accepted = host_decision && local_decision;
        peer.send(&ControlFrame::PairConfirm { accepted }).await?;
        if !accepted {
            return Err(SynkError::UntrustedPeer("pairing rejected or timed out".to_string()));
        }

        engine.trust_store.write().unwrap().pin_host(
            host_id,
            host_name.clone(),
            host_fp,
            ip_str.clone(),
            control_port,
        )?;
    }

    // Receive ephemeral ChaCha20-Poly1305 session key for low-latency UDP input.
    let udp_key = match peer.recv().await? {
        ControlFrame::UdpSessionKey(k) => k,
        other => {
            return Err(SynkError::Protocol(format!(
                "expected UdpSessionKey from host, got {other:?}"
            )))
        }
    };

    let udp_target = SocketAddr::new(ip, udp_port);
    *engine.udp_fast.write().unwrap() = Some(UdpFastSender::new(udp_target, &udp_key)?);

    let (tx, mut rx) = mpsc::unbounded_channel::<ControlFrame>();
    *engine.control_tx.write().unwrap() = Some(tx);
    *engine.connected_info.write().unwrap() = Some((host_name.clone(), ip_str.clone()));

    engine.push_event(MobileEvent::Connected {
        host_name: host_name.clone(),
        host_ip: ip_str,
        udp_port,
    });

    let loop_res = loop {
        tokio::select! {
            maybe_out = rx.recv() => {
                let Some(frame) = maybe_out else { break Ok(()); };
                if let Err(err) = peer.send(&frame).await {
                    break Err(err);
                }
            }
            incoming = peer.recv() => {
                let frame = match incoming {
                    Ok(f) => f,
                    Err(err) => break Err(err),
                };
                match frame {
                    ControlFrame::ClipboardText(clip) => {
                        if let Ok(clean) = sanitize_clipboard_text(&clip.text) {
                            engine.push_event(MobileEvent::IncomingClipboardText {
                                text: clean,
                                is_otp: clip.is_otp,
                            });
                        }
                    }
                    ControlFrame::ClipboardImage(img) => {
                        if let Ok(clean) = sanitize_clipboard_image(&img.bytes, 25 * 1024 * 1024) {
                            let png_base64 =
                                base64::engine::general_purpose::STANDARD.encode(&clean.png_bytes);
                            engine.push_event(MobileEvent::IncomingClipboardImage { png_base64 });
                        }
                    }
                    ControlFrame::FileComplete(done) => {
                        engine.push_event(MobileEvent::TransferStatus {
                            file_name: format!("transfer #{}", done.transfer_id),
                            verified: done.verified,
                        });
                    }
                    ControlFrame::Pong { timestamp_us } => {
                        let now = engine.ping_epoch.elapsed().as_micros() as u64;
                        engine.push_event(MobileEvent::LatencySample {
                            rtt_us: now.saturating_sub(timestamp_us),
                        });
                    }
                    _ => {}
                }
            }
        }
    };

    engine.disconnect();
    engine.push_event(MobileEvent::Disconnected {
        reason: match &loop_res {
            Ok(()) => "disconnected".to_string(),
            Err(err) => err.to_string(),
        },
    });
    loop_res
}
