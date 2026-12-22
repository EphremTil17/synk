//! The phone-side engine: one connection at a time, the allocation-free pointer path, and the
//! calls Kotlin makes through JNI.
//!
//! Ownership model: `Shared::state` says which connection attempt (identified by a generation
//! number) currently owns the session; `Shared::link` is what the hot paths read. Both only ever
//! change together, under `state`, and only for the owning generation, so a late teardown of an
//! old connection can never touch a newer one.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use synk_core::config::defaults::generate_device_id;
use synk_core::crypto::{build_client_config, random_bytes, DeviceIdentity, PeerTrustMode};
use synk_core::discovery::PeerAnnouncement;
use synk_core::error::{SynkError, SynkResult};
use synk_core::fsutil::write_atomic;
use synk_core::protocol::{
    AskAction, ClipboardTextFrame, ControlFrame, InputState, KeyEventFrame, TransferKind,
};
use synk_core::sanitize::{sanitize_clipboard_text, MAX_CLIPBOARD_IMAGE_BYTES};
use synk_core::session::SessionClosed;
use synk_core::transfer::{TransferSender, TransferState};
use synk_core::transport::UdpInputSender;
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::mpsc::OwnedPermit;
use tokio::sync::{mpsc, oneshot, Semaphore};
use tokio::task::AbortHandle;

use crate::discovery::{self, Runner};
use crate::events::{status_of, Event, EventQueue};
use crate::hosts::HostList;
use crate::incoming::{self, Groups, Input, Received, ReceiverInputs};
use crate::outgoing::OutItem;
use crate::spool;
use crate::storage::Storage;
use crate::telemetry::{monotonic_nanos, Telemetry, TelemetrySnapshot};
use crate::trust::{HostTrustStore, TrustedHostView};
use crate::{lock, read, session, write};

/// Outbound transfers that can wait in the queue; the one being sent has already left it.
pub(crate) const JOB_QUEUE: usize = 256;
/// Streams of unknown size that are copied to a temp file at the same time.
const MAX_SPOOLS: usize = 2;
/// Typed text goes out in `KeyEvent` frames of at most this many bytes (the wire limit is 16 KiB).
const KEY_TEXT_FRAME_BYTES: usize = 4 * 1024;
const IMAGE_NAME: &str = "clipboard.png";

/// Gaps between a button change's immediate packet and its two repeats, which land 4 ms and 16 ms
/// after the change. They cover a lost datagram without waiting for the next motion packet.
const BUTTON_REPEAT_GAPS: [Duration; 2] = [Duration::from_millis(4), Duration::from_millis(12)];

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredHost {
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
    pub control_port: u16,
    pub is_trusted: bool,
    /// `""` when the PC speaks our protocol, `"pc"` when its version is older, `"phone"` when newer.
    pub update_needed: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub device_id: String,
    pub device_name: String,
    pub connected_host: Option<String>,
    pub connected_ip: Option<String>,
    pub discovered_hosts: Vec<DiscoveredHost>,
    pub trusted_hosts: Vec<TrustedHostView>,
    pub telemetry: TelemetrySnapshot,
    /// This build's app version and commit (`synk_core::APP_VERSION`, `synk_core::BUILD_COMMIT`).
    pub app_version: &'static str,
    pub build_commit: &'static str,
}

/// What identifies a transfer before its source is ready to send.
pub(crate) struct OutMeta {
    pub id: u64,
    pub kind: TransferKind,
    pub name: String,
}

/// A clipboard image queued for sending; the descriptor is already owned by `file`.
pub(crate) struct OutJob {
    pub id: u64,
    pub kind: TransferKind,
    pub name: String,
    pub file: File,
    pub total: u64,
}

/// Button state and the UDP socket of one session. Kept apart from `Link` so the delayed repeats
/// of a button change hold nothing else alive.
pub(crate) struct PointerLink {
    sender: UdpInputSender,
    /// `buttons | press_left << 8 | press_right << 16 | press_middle << 24`. Held while a packet
    /// carrying it is sent, so a packet's sequence number never lets an older state overtake a newer
    /// one: the host would read that as a press, a release and a second press. Uncontended in
    /// practice (the touch thread and a short-lived repeat task), so it costs no allocation or wait.
    state: Mutex<u32>,
    telemetry: Arc<Telemetry>,
}

impl PointerLink {
    pub(crate) const fn new(sender: UdpInputSender, telemetry: Arc<Telemetry>) -> Self {
        Self {
            sender,
            state: Mutex::new(0),
            telemetry,
        }
    }

    /// Send one state packet carrying the current buttons, the given motion and `modifiers`.
    fn send(&self, dx: i16, dy: i16, wheel_x: i16, wheel_y: i16, modifiers: u8) -> bool {
        let state = lock(&self.state);
        self.transmit(*state, dx, dy, wheel_x, wheel_y, modifiers)
    }

    /// Send `state` with the given motion. The caller holds the `state` lock.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the state word packs the buttons and three press counters into one byte each"
    )]
    fn transmit(
        &self,
        state: u32,
        dx: i16,
        dy: i16,
        wheel_x: i16,
        wheel_y: i16,
        modifiers: u8,
    ) -> bool {
        let packet = InputState {
            buttons: state as u8,
            press: [(state >> 8) as u8, (state >> 16) as u8, (state >> 24) as u8],
            modifiers,
            dx,
            dy,
            wheel_y,
            wheel_x,
        };
        if self.sender.send(&packet).is_ok() {
            self.telemetry.packets_sent.fetch_add(1, Ordering::Relaxed);
            true
        } else {
            self.telemetry.send_errors.fetch_add(1, Ordering::Relaxed);
            false
        }
    }

    /// Store the new button state, counting every button that went from up to down, and send it.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the state lock stays held across `transmit`, so packets reach the wire in state order"
    )]
    fn set_buttons(&self, mask: u32) -> bool {
        let mask = mask & 0b111;
        let mut state = lock(&self.state);
        let old = *state;
        let mut next = (old & !0xFF) | mask;
        for button in 0..3 {
            if mask & (1 << button) != 0 && old & (1 << button) == 0 {
                let shift = 8 + 8 * button;
                let count = ((old >> shift) & 0xFF).wrapping_add(1) & 0xFF;
                next = (next & !(0xFF << shift)) | (count << shift);
            }
        }
        *state = next;
        self.transmit(next, 0, 0, 0, 0, 0)
    }
}

/// Outbound transfers (queued, spooling, streaming, or awaiting the peer's result) by id, with their
/// names. Closed for good when the session ends, so a transfer accepted after that is refused
/// instead of waiting for a verdict nobody will deliver.
pub(crate) struct Pending(Mutex<Option<HashMap<u64, String>>>);

impl Pending {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(Some(HashMap::new())))
    }

    /// False when the session already ended.
    pub(crate) fn register(&self, id: u64, name: String) -> bool {
        match lock(&self.0).as_mut() {
            Some(pending) => {
                pending.insert(id, name);
                true
            }
            None => false,
        }
    }

    pub(crate) fn name(&self, id: u64) -> Option<String> {
        lock(&self.0)
            .as_ref()
            .and_then(|pending| pending.get(&id).cloned())
    }

    pub(crate) fn take(&self, id: u64) -> Option<String> {
        lock(&self.0)
            .as_mut()
            .and_then(|pending| pending.remove(&id))
    }

    /// True once the session ended and teardown closed the registry. Unlike `SessionClosed::is_closed`
    /// this is set synchronously by teardown, even when the runtime is shutting down.
    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.0).is_none()
    }

    /// Refuse further transfers and return the ones still waiting.
    pub(crate) fn close(&self) -> Vec<(u64, String)> {
        lock(&self.0)
            .take()
            .map_or_default(|pending| pending.into_iter().collect())
    }
}

/// The established session as the hot paths and the JNI calls see it.
pub(crate) struct Link {
    /// The fingerprint of the certificate the host presented in this session's TLS handshake.
    pub peer_fp: [u8; 32],
    pub host_id: String,
    pub host_name: String,
    pub host_ip: String,
    pub pointer: Arc<PointerLink>,
    pub hi: mpsc::Sender<ControlFrame>,
    pub jobs: mpsc::Sender<OutJob>,
    /// What the phone sends: clipboard images from `jobs`, and the transfer list's files directly.
    pub sender: TransferSender,
    /// The receiver thread, for the user's stops of incoming transfers.
    pub receiver: ReceiverInputs,
    pub closed: SessionClosed,
    pub rtt_us: Arc<AtomicU64>,
    pub rtt_min_us: Arc<AtomicU64>,
    /// The PC's app version from its `Hello`.
    pub host_app_version: String,
    pub pending: Pending,
}

impl Link {
    /// Report how an outgoing transfer ended. Nothing happens for an id that is not pending.
    pub(crate) fn finish_transfer(
        &self,
        events: &EventQueue,
        id: u64,
        state: &TransferState,
        by_peer: bool,
    ) {
        if let Some(file_name) = self.pending.take(id) {
            let (state, reason) = status_of(state);
            events.push(Event::TransferStatus {
                transfer_id: id,
                incoming: false,
                file_name,
                state,
                reason,
                by_peer,
                uri: String::new(),
            });
        }
    }

    fn fail_pending(&self, events: &EventQueue) {
        for (transfer_id, file_name) in self.pending.close() {
            events.push(Event::TransferStatus {
                transfer_id,
                incoming: false,
                file_name,
                state: "failed",
                reason: "disconnected".to_owned(),
                by_peer: false,
                uri: String::new(),
            });
        }
    }
}

/// The connection attempt that owns the session.
struct Current {
    generation: u64,
    abort: AbortHandle,
    /// True once `Connected` was announced.
    live: bool,
    /// The user is pairing: whatever certificate the host shows is accepted after the code check.
    pairing_mode: bool,
    addr: SocketAddr,
}

#[derive(Default)]
struct SessionState {
    last_generation: u64,
    current: Option<Current>,
}

/// The discovery listener: how to start it, and the running task. No `runner` means discovery is off.
#[derive(Default)]
struct DiscoverySlot {
    runner: Option<Runner>,
    task: Option<AbortHandle>,
}

/// The TLS client configs, rebuilt only when what they were built from changes.
#[derive(Default)]
struct ClientConfigs {
    pairing: Option<Arc<rustls::ClientConfig>>,
    /// Built for the trust store's `generation`.
    pinned: Option<(u64, Arc<rustls::ClientConfig>)>,
}

pub(crate) struct Shared {
    pub(crate) handle: Handle,
    pub device_id: String,
    pub device_name: String,
    pub identity: DeviceIdentity,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub events: EventQueue,
    pub trust: Mutex<HostTrustStore>,
    /// Clipboard text and images from the PC.
    pub receive_enabled: AtomicBool,
    /// Files and folders from the PC.
    pub files_enabled: AtomicBool,
    /// The folder each unfinished folder transfer from the PC landed in.
    pub groups: Mutex<Groups>,
    /// Incoming files open now, by file key, with their folder transfer's key: what is kept for
    /// them is never discarded (`incoming::discard_kept`).
    pub live: Mutex<HashMap<[u8; 16], Option<[u8; 16]>>>,
    /// Files committed in the last 7 days, so one offered again is not saved twice.
    pub received: Mutex<Received>,
    /// Where received files go and sent files come from; set by Kotlin at start.
    storage: RwLock<Option<Arc<dyn Storage>>>,
    pub telemetry: Arc<Telemetry>,
    /// Read by every hot call; written only when a session starts or ends.
    link: RwLock<Option<Arc<Link>>>,
    state: Mutex<SessionState>,
    hosts: Mutex<HostList>,
    local_addrs: Mutex<discovery::LocalAddrs>,
    discovery: Mutex<DiscoverySlot>,
    client_configs: Mutex<ClientConfigs>,
    /// Streams of unknown size being copied; the rest wait here.
    spool_slots: Arc<Semaphore>,
    /// The open pairing prompt: its id and where the user's answer goes.
    pub pairing: Mutex<Option<(u64, oneshot::Sender<bool>)>>,
    next_transfer: AtomicU64,
}

impl Shared {
    pub(crate) fn current_link(&self) -> Option<Arc<Link>> {
        read(&self.link).clone()
    }

    pub(crate) fn storage(&self) -> Option<Arc<dyn Storage>> {
        read(&self.storage).clone()
    }

    /// The TLS client config for a connect: one that accepts any host while pairing, else one
    /// that accepts only the pinned hosts. Built on first use and again only after the pins change.
    pub(crate) fn client_config(
        &self,
        pairing_mode: bool,
    ) -> SynkResult<Arc<rustls::ClientConfig>> {
        if pairing_mode {
            let cached = lock(&self.client_configs).pairing.clone();
            if let Some(config) = cached {
                return Ok(config);
            }
            let config = build_client_config(&self.identity, PeerTrustMode::PairingOnly)?;
            lock(&self.client_configs).pairing = Some(Arc::clone(&config));
            return Ok(config);
        }
        let current = lock(&self.trust).generation();
        let cached = lock(&self.client_configs).pinned.clone();
        if let Some((built_for, config)) = cached {
            if built_for == current {
                return Ok(config);
            }
        }
        let (generation, fingerprints) = {
            let trust = lock(&self.trust);
            (trust.generation(), trust.fingerprints().clone())
        };
        let config = build_client_config(&self.identity, PeerTrustMode::Pinned(fingerprints))?;
        lock(&self.client_configs).pinned = Some((generation, Arc::clone(&config)));
        Ok(config)
    }

    pub(crate) fn register_prompt(&self, generation: u64, answer: oneshot::Sender<bool>) -> bool {
        let state = lock(&self.state);
        if state.current.as_ref().map(|c| c.generation) != Some(generation) {
            return false;
        }
        *lock(&self.pairing) = Some((generation, answer));
        drop(state);
        true
    }

    /// Start connecting, replacing whatever connection or attempt exists.
    fn connect(
        self: &Arc<Self>,
        addr: SocketAddr,
        pairing_mode: bool,
        user_initiated: bool,
    ) -> u64 {
        let mut state = lock(&self.state);
        state.last_generation += 1;
        let generation = state.last_generation;
        if let Some(old) = state.current.take() {
            let announce = old.live;
            self.stop(&old, "switched", "switched to another connection", announce);
        }
        let task = self.handle.spawn(session::run(
            Arc::clone(self),
            generation,
            addr,
            pairing_mode,
            user_initiated,
        ));
        state.current = Some(Current {
            generation,
            abort: task.abort_handle(),
            live: false,
            pairing_mode,
            addr,
        });
        drop(state);
        generation
    }

    /// Stop `old` and clear its link. Called with the `state` lock held.
    fn stop(self: &Arc<Self>, old: &Current, code: &'static str, reason: &str, announce: bool) {
        old.abort.abort();
        self.clear_link();
        if announce {
            self.events.push(Event::Disconnected {
                generation: None,
                reason: reason.to_owned(),
                code,
            });
        }
    }

    /// Tear the session's link down. No session is connected afterwards, so discovery runs again.
    fn clear_link(self: &Arc<Self>) {
        let link = write(&self.link).take();
        if let Some(link) = link {
            link.closed.close();
            link.fail_pending(&self.events);
        }
        self.start_discovery();
    }

    fn disconnect(self: &Arc<Self>) {
        let mut state = lock(&self.state);
        if let Some(current) = state.current.take() {
            self.stop(&current, "user", "disconnected", true);
        }
    }

    /// Remove the pins for `device_id`, then end the live session if its host is no longer pinned
    /// (whatever id it announced, and even if saving the file failed), and drop a reconnect that is
    /// still in flight to the forgotten host's stored address, since it was started with the old
    /// pins. Other attempts are left alone: `install_link` refuses any host that is not pinned.
    /// The save result is returned last.
    fn forget_host(self: &Arc<Self>, device_id: &str) -> SynkResult<()> {
        let (endpoints, saved) = {
            let mut trust = lock(&self.trust);
            (trust.endpoints_of(device_id), trust.remove(device_id))
        };
        if !endpoints.is_empty() {
            self.end_unpinned(&endpoints);
        }
        saved.map(|_| ())
    }

    fn end_unpinned(self: &Arc<Self>, forgotten: &[(String, u16)]) {
        let mut state = lock(&self.state);
        let live_host_forgotten = read(&self.link)
            .as_ref()
            .is_some_and(|link| !lock(&self.trust).contains(&link.peer_fp));
        let stale_attempt = state.current.as_ref().is_some_and(|current| {
            !current.live
                && !current.pairing_mode
                && forgotten.iter().any(|(ip, port)| {
                    *port == current.addr.port() && *ip == current.addr.ip().to_string()
                })
        });
        if live_host_forgotten || stale_attempt {
            if let Some(current) = state.current.take() {
                self.stop(&current, "user", "host forgotten", true);
            }
        }
    }

    /// Publish the session as live, unless a newer attempt has taken over meanwhile or the host is
    /// not pinned (the handshake pinned it when it paired it; it may have been forgotten since).
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the state lock stays held while the link is published and the event queued, so a concurrent disconnect or attempt cannot interleave"
    )]
    pub(crate) fn install_link(&self, generation: u64, link: Arc<Link>) -> bool {
        let mut state = lock(&self.state);
        let Some(current) = state
            .current
            .as_mut()
            .filter(|current| current.generation == generation)
        else {
            return false;
        };
        if !lock(&self.trust).contains(&link.peer_fp) {
            state.current = None;
            self.events.push(Event::Error {
                generation,
                code: "pairing_required",
                message: "this PC is no longer in your paired list".to_owned(),
            });
            return false;
        }
        current.live = true;
        self.telemetry.reset();
        let connected = Event::Connected {
            host_id: link.host_id.clone(),
            host_name: link.host_name.clone(),
            host_ip: link.host_ip.clone(),
            host_app_version: link.host_app_version.clone(),
        };
        // Publish the link first: Kotlin reacts to the event by sending.
        *write(&self.link) = Some(link);
        self.stop_discovery();
        self.events.push(connected);
        true
    }

    /// The session of `generation` ended on its own. Does nothing if it no longer owns the session.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the state lock stays held while the session is torn down and its event queued, so a concurrent connect cannot interleave"
    )]
    pub(crate) fn end_session(self: &Arc<Self>, generation: u64, code: &'static str, reason: &str) {
        let mut state = lock(&self.state);
        if state.current.as_ref().map(|c| c.generation) != Some(generation) {
            return;
        }
        state.current = None;
        self.clear_link();
        self.events.push(Event::Disconnected {
            generation: None,
            reason: reason.to_owned(),
            code,
        });
    }

    /// The attempt of `generation` failed before it was live. Does nothing if it was replaced.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the state lock stays held while the failure events are queued, so a concurrent connect cannot interleave"
    )]
    pub(crate) fn attempt_failed(&self, generation: u64, error: &SynkError) {
        let mut state = lock(&self.state);
        if state.current.as_ref().map(|c| c.generation) != Some(generation) {
            return;
        }
        state.current = None;
        let (code, message) = session::classify(error);
        let disconnected = match error {
            SynkError::HandshakeRejected
            | SynkError::PairingClosed
            | SynkError::PairingRejected => Some("rejected"),
            SynkError::PeerMismatch => Some("peer_mismatch"),
            _ => None,
        };
        self.events.push(Event::Error {
            generation,
            code,
            message: message.clone(),
        });
        if let Some(code) = disconnected {
            self.events.push(Event::Disconnected {
                generation: Some(generation),
                reason: message,
                code,
            });
        }
    }

    /// The attempt of `generation` was turned away with `HostBusy` because another phone is live.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the state lock stays held while the event is queued, so a concurrent connect cannot interleave"
    )]
    pub(crate) fn host_busy(&self, generation: u64, host_name: &str, peer_name: &str) {
        let mut state = lock(&self.state);
        if state.current.as_ref().map(|c| c.generation) != Some(generation) {
            return;
        }
        state.current = None;
        let who = if peer_name.is_empty() {
            "another device"
        } else {
            peer_name
        };
        self.events.push(Event::Error {
            generation,
            code: "host_busy",
            message: format!("{host_name} is connected to {who}. Tap Connect to switch."),
        });
    }

    /// Start listening for beacons unless it already is, or discovery is off.
    fn start_discovery(self: &Arc<Self>) {
        let mut slot = lock(&self.discovery);
        let Some(runner) = slot.runner else { return };
        if slot.task.is_none() {
            slot.task = Some(self.handle.spawn(runner(Arc::clone(self))).abort_handle());
        }
    }

    fn stop_discovery(&self) {
        let task = lock(&self.discovery).task.take();
        if let Some(task) = task {
            task.abort();
        }
    }

    /// Stop discovery for good (the engine is shutting down).
    fn disable_discovery(&self) {
        let mut slot = lock(&self.discovery);
        slot.runner = None;
        if let Some(task) = slot.task.take() {
            task.abort();
        }
    }

    pub(crate) fn host_seen(&self, announcement: PeerAnnouncement) {
        if announcement.beacon.device_id == self.device_id {
            return;
        }
        let now = Instant::now();
        if lock(&self.local_addrs).is_self_or_loopback(announcement.source_ip, now) {
            return;
        }
        let trusted = lock(&self.trust).is_trusted_id(&announcement.beacon.device_id);
        if lock(&self.hosts).seen(announcement, trusted, now) {
            self.events.push(Event::HostsChanged);
        }
    }

    pub(crate) fn tick_hosts(&self) {
        if lock(&self.hosts).tick(Instant::now()) {
            self.events.push(Event::HostsChanged);
        }
    }

    pub(crate) fn next_host_wake(&self) -> Option<Instant> {
        lock(&self.hosts).next_wake()
    }

    /// Copy `source` to a temp file once one of the `MAX_SPOOLS` slots is free, then queue it in
    /// the job slot `permit` holds. The wait ends early when the session does.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the lint looks inside `select!`, where the branch futures are dropped as soon as one completes"
    )]
    fn spool_later(
        self: &Arc<Self>,
        link: Arc<Link>,
        permit: OwnedPermit<OutJob>,
        meta: OutMeta,
        source: impl Read + Send + 'static,
    ) {
        let shared = Arc::clone(self);
        self.handle.spawn(async move {
            let mut closed = link.closed.clone();
            let acquire = Arc::clone(&shared.spool_slots).acquire_owned();
            let slot = tokio::select! {
                slot = acquire => slot,
                _ = closed.wait() => return,
            };
            let Ok(slot) = slot else { return };
            let dir = shared.cache_dir.join("outgoing");
            let _ = tokio::task::spawn_blocking(move || {
                spool::spool_and_queue(&dir, &shared.events, &link, permit, meta, source);
                drop(slot);
            })
            .await;
        });
    }
}

pub struct Engine {
    shared: Arc<Shared>,
    runtime: Mutex<Option<Runtime>>,
}

impl Engine {
    /// Start the engine inside the app's private `data_dir`; incoming clipboard images go under
    /// `cache_dir`, files through the `Storage` given to `set_storage`.
    pub fn start(data_dir: &Path, cache_dir: &Path, device_name: &str) -> SynkResult<Self> {
        // Discovery listens on 0.0.0.0:41720. Only the phone runs it: on a desktop test host that bind
        // raises a firewall prompt for every (hash-named) test binary.
        let runner: Option<Runner> = cfg!(target_os = "android").then_some(discovery::runner);
        Self::start_with(data_dir, cache_dir, device_name, runner)
    }

    fn start_with(
        data_dir: &Path,
        cache_dir: &Path,
        device_name: &str,
        discovery: Option<Runner>,
    ) -> SynkResult<Self> {
        std::fs::create_dir_all(data_dir)?;
        let id_file = data_dir.join("device_id.txt");
        let device_id = match std::fs::read_to_string(&id_file) {
            Ok(id) if !id.trim().is_empty() => id.trim().to_owned(),
            _ => {
                let fresh = generate_device_id();
                write_atomic(&id_file, fresh.as_bytes())?;
                fresh
            }
        };
        let identity = DeviceIdentity::load_or_create(&data_dir.join("identity"), &device_id)?;
        let trust = HostTrustStore::load(data_dir)?;

        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("synk-engine")
            .enable_all()
            .build()
            .map_err(|err| {
                SynkError::Transport(format!("cannot start the async runtime: {err}"))
            })?;

        let shared = Arc::new(Shared {
            handle: runtime.handle().clone(),
            device_id,
            device_name: device_name.to_owned(),
            identity,
            data_dir: data_dir.to_owned(),
            cache_dir: cache_dir.to_owned(),
            events: EventQueue::new(),
            trust: Mutex::new(trust),
            receive_enabled: AtomicBool::new(true),
            files_enabled: AtomicBool::new(true),
            groups: Mutex::new(Groups::load(data_dir.join("transfers").join("groups.txt"))),
            live: Mutex::new(HashMap::new()),
            received: Mutex::new(Received::load(
                data_dir.join("transfers").join("received.txt"),
            )),
            storage: RwLock::new(None),
            telemetry: Arc::new(Telemetry::new()),
            link: RwLock::new(None),
            state: Mutex::new(SessionState::default()),
            hosts: Mutex::new(HostList::new()),
            local_addrs: Mutex::new(discovery::LocalAddrs::system()),
            discovery: Mutex::new(DiscoverySlot {
                runner: discovery,
                task: None,
            }),
            client_configs: Mutex::new(ClientConfigs::default()),
            spool_slots: Arc::new(Semaphore::new(MAX_SPOOLS)),
            pairing: Mutex::new(None),
            next_transfer: AtomicU64::new(first_transfer_id()),
        });
        shared.start_discovery();
        Ok(Self {
            shared,
            runtime: Mutex::new(Some(runtime)),
        })
    }

    pub fn snapshot(&self) -> Snapshot {
        let shared = &self.shared;
        let (trusted_hosts, mut discovered_hosts) = {
            let trust = lock(&shared.trust);
            let hosts = lock(&shared.hosts);
            let discovered: Vec<DiscoveredHost> = hosts
                .live(Instant::now())
                .map(|host| DiscoveredHost {
                    is_trusted: trust.is_trusted_id(&host.device_id),
                    ..host.clone()
                })
                .collect();
            drop(hosts);
            (trust.views(), discovered)
        };
        discovered_hosts.sort_by(|a, b| a.device_name.cmp(&b.device_name));

        let link = shared.current_link();
        Snapshot {
            device_id: shared.device_id.clone(),
            device_name: shared.device_name.clone(),
            connected_host: link.as_ref().map(|l| l.host_name.clone()),
            connected_ip: link.as_ref().map(|l| l.host_ip.clone()),
            discovered_hosts,
            trusted_hosts,
            telemetry: shared.telemetry.snapshot(link.as_ref().map_or((0, 0), |l| {
                (
                    l.rtt_us.load(Ordering::Relaxed),
                    l.rtt_min_us.load(Ordering::Relaxed),
                )
            })),
            app_version: synk_core::APP_VERSION,
            build_commit: synk_core::BUILD_COMMIT,
        }
    }

    /// Block until the next event. `None` once the engine has been shut down.
    pub fn wait_next_event(&self) -> Option<Event> {
        self.shared.events.wait()
    }

    /// Connect (or pair, with `pairing_mode`) to a host; a connection that already exists is replaced.
    /// Automatic reconnects leave `user_initiated` false; a tap on Connect sets it true so the PC
    /// may take over from another phone.
    pub fn connect(&self, ip: &str, port: u16, pairing_mode: bool) {
        self.connect_with_intent(ip, port, pairing_mode, false);
    }

    /// Connect with explicit user-initiated intent (`Hello.features` bit 0).
    /// Returns the attempt generation, or zero if the attempt could not start.
    pub fn connect_with_intent(
        &self,
        ip: &str,
        port: u16,
        pairing_mode: bool,
        user_initiated: bool,
    ) -> u64 {
        let Ok(addr) = ip.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, port)) else {
            self.shared.events.push(Event::Error {
                generation: 0,
                code: "io",
                message: "invalid host address".to_owned(),
            });
            return 0;
        };
        let update_needed = lock(&self.shared.hosts).update_needed_at(ip, port, Instant::now());
        let message = match update_needed {
            "pc" => session::OLDER_PC,
            "phone" => session::NEWER_PC,
            _ => return self.shared.connect(addr, pairing_mode, user_initiated),
        };
        self.shared.events.push(Event::Error {
            generation: 0,
            code: "protocol",
            message: message.to_owned(),
        });
        0
    }

    /// Cancel only the pending pairing retry. A user disconnect would forget the last PC.
    pub fn cancel_pairing_attempt(&self, generation: u64) {
        let mut state = lock(&self.shared.state);
        if let Some(attempt) = state.current.take_if(|attempt| {
            attempt.generation == generation && attempt.pairing_mode && !attempt.live
        }) {
            attempt.abort.abort();
        }
    }

    /// Answer the open pairing prompt.
    pub fn respond_pairing(&self, approve: bool) {
        let pending = lock(&self.shared.pairing).take();
        if let Some((_, answer)) = pending {
            let _ = answer.send(approve);
        }
    }

    pub fn disconnect(&self) {
        self.shared.disconnect();
    }

    /// Remove the pin for `device_id` and end the session if it is connected to that host.
    pub fn forget_host(&self, device_id: &str) -> SynkResult<()> {
        self.shared.forget_host(device_id)
    }

    pub fn set_clipboard_receive(&self, enabled: bool) {
        self.shared
            .receive_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Whether files and folders from the PC are accepted; when off they are refused with
    /// `FILES_OFF`.
    pub fn set_files_receive(&self, enabled: bool) {
        self.shared.files_enabled.store(enabled, Ordering::Relaxed);
    }

    /// Where received files are saved and sent files are read from. Until it is set, files from
    /// the PC are refused and none can be sent.
    pub fn set_storage(&self, storage: Arc<dyn Storage>) {
        *write(&self.shared.storage) = Some(storage);
    }

    /// Queue a file or directory of the transfer list behind everything queued before it. Its
    /// progress and end arrive as `TransferProgress` and `TransferStatus`. False when not
    /// connected, when no storage is set, or when the id is in use.
    pub fn send_item(&self, item: OutItem) -> bool {
        let (Some(link), Some(storage)) = (self.shared.current_link(), self.shared.storage())
        else {
            return false;
        };
        let id = item.transfer_id;
        if link.pending.name(id).is_some() || !link.pending.register(id, item.name.clone()) {
            return false;
        }
        if link.sender.send(item.into_outgoing(storage)) {
            true
        } else {
            link.pending.take(id);
            false
        }
    }

    /// Pause (`keep`) or cancel one transfer in either direction. False when not connected.
    pub fn stop_transfer(&self, transfer_id: u64, incoming: bool, keep: bool) -> bool {
        let Some(link) = self.shared.current_link() else {
            return false;
        };
        if incoming {
            link.receiver.control(Input::Stop { transfer_id, keep });
        } else {
            drop(link.sender.stop(transfer_id, keep));
        }
        true
    }

    /// Pause (`keep`) or cancel every file of a folder transfer. False when not connected.
    pub fn stop_group(&self, group_key: [u8; 16], incoming: bool, keep: bool) -> bool {
        let Some(link) = self.shared.current_link() else {
            return false;
        };
        if incoming {
            link.receiver.control(Input::StopGroup { group_key, keep });
        } else {
            drop(link.sender.stop_group(group_key, keep));
        }
        true
    }

    /// Ask the PC about the file `key` it sends (or the folder `key` when `whole_group`): resume,
    /// retry or cancel it. A cancel stops what is open of it and deletes what is kept at once.
    /// False when not connected.
    pub fn ask(&self, key: [u8; 16], whole_group: bool, action: AskAction) -> bool {
        let Some(link) = self.shared.current_link() else {
            return false;
        };
        link.receiver.control(Input::Ask {
            key,
            whole_group,
            action,
        });
        true
    }

    /// The folder transfer `key` from the PC is done or cancelled: its directories arriving late
    /// still land in its folder (for 7 days), and its name is free for a new folder.
    pub fn finish_group(&self, key: [u8; 16]) {
        lock(&self.shared.groups).finish(&key);
    }

    /// Delete what is kept for a resume of the file `key` (of every member of the folder `key`
    /// when `whole_group`), connected or not: the user deleted its failed or cancelled row. A file
    /// the PC is sending again right now keeps its own.
    pub fn discard_kept(&self, key: [u8; 16], whole_group: bool) {
        incoming::discard_kept(&self.shared, &key, whole_group);
    }

    /// Where every partial kept for a resume is, so the platform keeps access to those places.
    pub fn kept_partials(&self) -> Vec<String> {
        incoming::stored(&incoming::records_dir(&self.shared.data_dir))
            .into_iter()
            .map(|(_, record)| record.partial)
            .collect()
    }

    /// Tell the PC that this phone no longer has the file (or folder) `key` it asked about.
    pub fn unavailable(&self, key: [u8; 16], whole_group: bool, reason: &str) -> bool {
        self.shared.current_link().is_some_and(|link| {
            link.sender.unavailable(key, whole_group, reason);
            true
        })
    }

    /// Hot path, called from the touch thread: no allocation and no lock a slow path holds.
    /// `event_nanos` is the sample time on `CLOCK_MONOTONIC`.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the read guard keeps the link alive for the send; cloning the `Arc` would add two atomic operations to every touch event"
    )]
    pub fn send_pointer(
        &self,
        dx8: i16,
        dy8: i16,
        wheel_x: i16,
        wheel_y: i16,
        event_nanos: u64,
        modifiers: u8,
    ) -> bool {
        let link = read(&self.shared.link);
        let Some(link) = link.as_ref() else {
            return false;
        };
        let sent = link.pointer.send(dx8, dy8, wheel_x, wheel_y, modifiers);
        if sent && event_nanos != 0 && (dx8 != 0 || dy8 != 0 || wheel_x != 0 || wheel_y != 0) {
            let micros = monotonic_nanos().saturating_sub(event_nanos) / 1000;
            self.shared.telemetry.touch_to_wire.record_us(micros);
        }
        sent
    }

    /// Apply a new button mask (`1` left, `2` right, `4` middle): one packet now, and two repeats
    /// shortly after in case a datagram is lost.
    pub fn set_buttons(&self, mask: u32) -> bool {
        let pointer = {
            let link = read(&self.shared.link);
            match link.as_ref() {
                Some(link) => Arc::clone(&link.pointer),
                None => return false,
            }
        };
        let sent = pointer.set_buttons(mask);
        self.shared.handle.spawn(async move {
            for gap in BUTTON_REPEAT_GAPS {
                tokio::time::sleep(gap).await;
                pointer.send(0, 0, 0, 0, 0);
            }
        });
        sent
    }

    /// Type `text` on the PC, in frames of at most `KEY_TEXT_FRAME_BYTES` cut at char boundaries.
    /// False when not connected or when a frame cannot be queued; nothing after that frame is sent.
    pub fn send_key_text(&self, text: &str) -> bool {
        let Some(link) = self.shared.current_link() else {
            return false;
        };
        let mut rest = text;
        while !rest.is_empty() {
            let mut end = rest.len().min(KEY_TEXT_FRAME_BYTES);
            while !rest.is_char_boundary(end) {
                end -= 1;
            }
            let (frame, tail) = rest.split_at(end);
            let key = ControlFrame::KeyEvent(KeyEventFrame {
                text: frame.to_owned(),
                virtual_key: 0,
                is_down: true,
            });
            if link.hi.try_send(key).is_err() {
                return false;
            }
            rest = tail;
        }
        true
    }

    pub fn send_virtual_key(&self, virtual_key: u16, is_down: bool) -> bool {
        self.send_interactive(ControlFrame::KeyEvent(KeyEventFrame {
            text: String::new(),
            virtual_key,
            is_down,
        }))
    }

    pub fn send_clipboard_text(&self, text: String, sensitive: bool) -> bool {
        if let Err(err) = sanitize_clipboard_text(&text) {
            tracing::debug!(error = %err, "clipboard text refused");
            return false;
        }
        self.send_interactive(ControlFrame::ClipboardText(ClipboardTextFrame {
            text,
            sensitive,
        }))
    }

    /// Send the image behind `file` as the PC's clipboard image, unmodified (the PC sanitizes it).
    /// Takes ownership of `file` whatever the outcome.
    pub fn send_image(&self, file: File, size_hint: i64) -> bool {
        self.enqueue(
            TransferKind::ClipboardImage,
            IMAGE_NAME.to_owned(),
            file,
            size_hint,
        )
    }

    /// End any session, wake every event waiter with `None`, and stop the runtime.
    pub fn shutdown(&self) {
        self.shared.disable_discovery();
        self.shared.disconnect();
        self.shared.events.close();
        let runtime = lock(&self.runtime).take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }

    fn send_interactive(&self, frame: ControlFrame) -> bool {
        self.shared
            .current_link()
            .is_some_and(|link| link.hi.try_send(frame).is_ok())
    }

    /// Queue a transfer in one of the `JOB_QUEUE` slots; false when none is free or the session ended.
    /// A source that is not a regular file is spooled to a temp file first (two at a time); its verdict,
    /// including a refusal for size, then arrives as `TransferStatus`.
    fn enqueue(&self, kind: TransferKind, name: String, file: File, size_hint: i64) -> bool {
        let Some(link) = self.shared.current_link() else {
            return false;
        };
        let known = regular_len(&file);
        let hinted = known.or_else(|| u64::try_from(size_hint).ok());
        if kind == TransferKind::ClipboardImage
            && hinted.is_some_and(|total| total > MAX_CLIPBOARD_IMAGE_BYTES as u64)
        {
            return false;
        }
        let Ok(permit) = link.jobs.clone().try_reserve_owned() else {
            return false;
        };
        let id = self.shared.next_transfer.fetch_add(1, Ordering::Relaxed);
        if !link.pending.register(id, name.clone()) {
            return false;
        }
        match known {
            Some(total) => {
                permit.send(OutJob {
                    id,
                    kind,
                    name,
                    file,
                    total,
                });
            }
            None => self.shared.spool_later(
                link,
                permit,
                OutMeta { id, kind, name },
                spool::pollable(file),
            ),
        }
        true
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A random first transfer id, so it practically never equals one the PC picked: a `TransferCancel`
/// or result for the PC's transfer must not hit ours. Below 2^63 so counting up never wraps to 0
/// and Kotlin can read the id as a signed `Long`.
fn first_transfer_id() -> u64 {
    (u64::from_be_bytes(random_bytes::<8>()) >> 1).max(1)
}

/// The number of bytes to offer: the file size for a regular file. Anything else (a pipe, even
/// with a size hint) gives `None` and is spooled to a regular file first, because the sender reads
/// at offsets.
fn regular_len(file: &File) -> Option<u64> {
    match file.metadata() {
        Ok(meta) if meta.is_file() => Some(meta.len()),
        _ => None,
    }
}

/// Test doubles shared by the unit tests of the engine and the spooler.
#[cfg(test)]
pub(crate) mod test_support {
    use synk_core::session::{Session, SessionHandles};
    use synk_core::transport::{FrameReader, FrameWriter};

    use super::*;

    /// A `Link` over a real session whose far end is an idle in-memory pipe.
    pub(crate) struct TestLink {
        pub link: Arc<Link>,
        pub jobs: mpsc::Receiver<OutJob>,
        pub hi_rx: mpsc::Receiver<ControlFrame>,
        _handles: SessionHandles,
        _peer: tokio::io::DuplexStream,
        _udp: std::net::UdpSocket,
    }

    /// Build a link whose job queue holds `queue` entries and whose interactive queue `hi_queue`
    /// frames. `handle` is the runtime the session runs on.
    pub(crate) fn test_link(
        handle: &Handle,
        peer_fp: [u8; 32],
        queue: usize,
        hi_queue: usize,
    ) -> TestLink {
        let _entered = handle.enter();
        let (near, peer) = tokio::io::duplex(1024);
        let (read, write) = tokio::io::split(near);
        let handles = Session::start(FrameReader::new(read), FrameWriter::new(write));

        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender =
            UdpInputSender::connect(udp.local_addr().unwrap(), &random_bytes::<32>()).unwrap();
        let (jobs_tx, jobs) = mpsc::channel(queue);
        let (hi, hi_rx) = mpsc::channel(hi_queue);
        let receiver = ReceiverInputs {
            frames: mpsc::channel(1).0,
            controls: mpsc::unbounded_channel().0,
        };
        let link = Arc::new(Link {
            peer_fp,
            host_id: "pc-1".into(),
            host_name: "PC".into(),
            host_ip: "127.0.0.1".into(),
            pointer: Arc::new(PointerLink::new(sender, Arc::new(Telemetry::new()))),
            hi,
            jobs: jobs_tx,
            sender: TransferSender::start(handles.bulk.clone(), Arc::new(|_| {})),
            receiver,
            closed: handles.closed.clone(),
            rtt_us: Arc::clone(&handles.rtt_us),
            rtt_min_us: Arc::clone(&handles.rtt_min_us),
            host_app_version: "0.5.0".into(),
            pending: Pending::new(),
        });
        TestLink {
            link,
            jobs,
            hi_rx,
            _handles: handles,
            _peer: peer,
            _udp: udp,
        }
    }

    /// Start a connection attempt the way `Shared::connect` does, but running nothing.
    /// Returns its generation and the stand-in task.
    pub(crate) fn begin_attempt(
        shared: &Shared,
        pairing_mode: bool,
        addr: SocketAddr,
    ) -> (u64, tokio::task::JoinHandle<()>) {
        let mut state = lock(&shared.state);
        state.last_generation += 1;
        let generation = state.last_generation;
        let task = shared.handle.spawn(std::future::pending::<()>());
        state.current = Some(Current {
            generation,
            abort: task.abort_handle(),
            live: false,
            pairing_mode,
            addr,
        });
        drop(state);
        (generation, task)
    }

    /// Make `link` the live session of `shared`, as a finished handshake does.
    pub(crate) fn adopt(shared: &Shared, link: &Arc<Link>) -> bool {
        let (generation, _) = begin_attempt(shared, false, SocketAddr::from(([127, 0, 0, 1], 1)));
        shared.install_link(generation, Arc::clone(link))
    }
}

#[cfg(test)]
mod tests {
    use std::net::UdpSocket;

    use synk_core::crypto::UdpOpener;
    use synk_core::protocol::MODIFIER_CTRL;

    use super::test_support::{self, test_link, TestLink};
    use super::*;

    fn pointer_pair() -> (PointerLink, UdpSocket, UdpOpener) {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let key = random_bytes::<32>();
        let sender = UdpInputSender::connect(rx.local_addr().unwrap(), &key).unwrap();
        (
            PointerLink::new(sender, Arc::new(Telemetry::new())),
            rx,
            UdpOpener::new(&key),
        )
    }

    fn next(rx: &UdpSocket, opener: &mut UdpOpener) -> InputState {
        let mut buf = [0u8; 64];
        let (len, _) = rx.recv_from(&mut buf).unwrap();
        opener.open(&buf[..len]).unwrap().1
    }

    #[test]
    fn button_press_counters_count_only_up_to_down_edges() {
        let (pointer, rx, mut opener) = pointer_pair();
        assert!(pointer.set_buttons(0b001));
        let down = next(&rx, &mut opener);
        assert_eq!((down.buttons, down.press), (0b001, [1, 0, 0]));
        assert_eq!((down.dx, down.dy, down.wheel_x, down.wheel_y), (0, 0, 0, 0));

        // Left stays held while middle goes down: only the middle counter moves.
        assert!(pointer.set_buttons(0b101));
        let both = next(&rx, &mut opener);
        assert_eq!((both.buttons, both.press), (0b101, [1, 0, 1]));

        assert!(pointer.set_buttons(0));
        let up = next(&rx, &mut opener);
        assert_eq!((up.buttons, up.press), (0, [1, 0, 1]));

        assert!(pointer.set_buttons(0b010));
        let right = next(&rx, &mut opener);
        assert_eq!((right.buttons, right.press), (0b010, [1, 1, 1]));
    }

    /// Each packet is read as it is sent: Linux's default receive buffer holds only a few hundred
    /// small datagrams, so 513 unread ones would be dropped there.
    #[test]
    fn press_counters_wrap_at_256_and_bits_above_the_mask_are_ignored() {
        let (pointer, rx, mut opener) = pointer_pair();
        for _ in 0..256 {
            pointer.set_buttons(0b001);
            next(&rx, &mut opener);
            pointer.set_buttons(0);
            next(&rx, &mut opener);
        }
        pointer.set_buttons(0b1000_0001);
        let last = next(&rx, &mut opener);
        assert_eq!((last.buttons, last.press[0]), (1, 1));
    }

    #[test]
    fn motion_packets_carry_the_current_button_state() {
        let (pointer, rx, mut opener) = pointer_pair();
        pointer.set_buttons(0b001);
        next(&rx, &mut opener);
        assert!(pointer.send(8, -8, 120, -120, MODIFIER_CTRL));
        let moved = next(&rx, &mut opener);
        assert_eq!(
            (
                moved.buttons,
                moved.press,
                moved.dx,
                moved.dy,
                moved.wheel_x,
                moved.wheel_y,
                moved.modifiers
            ),
            (1, [1, 0, 0], 8, -8, 120, -120, MODIFIER_CTRL)
        );
        assert_eq!(pointer.telemetry.packets_sent.load(Ordering::Relaxed), 2);
        pointer.set_buttons(0b001);
        assert_eq!(
            next(&rx, &mut opener).modifiers,
            0,
            "a button repeat holds no Ctrl"
        );
    }

    /// A packet's state and its sequence number are fixed together: whatever the interleaving of
    /// motion packets and button changes, the press counters the host reads never go backwards.
    #[test]
    fn a_state_packet_never_overtakes_a_newer_one() {
        let (pointer, rx, mut opener) = pointer_pair();
        rx.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (mut last_press, mut seen) = (0u8, 0u32);
            while let Ok((len, _)) = rx.recv_from(&mut buf) {
                let (_, state) = opener.open(&buf[..len]).unwrap();
                assert!(state.press[0] >= last_press, "press counter went backwards");
                last_press = state.press[0];
                seen += 1;
            }
            (last_press, seen)
        });

        let pointer = Arc::new(pointer);
        let done = Arc::new(AtomicBool::new(false));
        let mover = {
            let (pointer, done) = (Arc::clone(&pointer), Arc::clone(&done));
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    pointer.send(1, 1, 0, 0, 0);
                    std::thread::yield_now();
                }
            })
        };
        for _ in 0..100 {
            pointer.set_buttons(0b001);
            pointer.set_buttons(0);
            std::thread::yield_now();
        }
        done.store(true, Ordering::Relaxed);
        mover.join().unwrap();

        let (last_press, seen) = reader.join().unwrap();
        assert!(seen >= 100, "{seen} packets arrived");
        assert!(last_press > 0);
    }

    #[test]
    fn a_transfer_registered_after_the_session_ended_is_refused_and_reported_once() {
        let pending = Pending::new();
        assert!(pending.register(1, "a.txt".into()));
        assert!(pending.register(2, "b.txt".into()));
        assert_eq!(pending.take(2).as_deref(), Some("b.txt"));
        assert_eq!(pending.take(2), None, "a verdict is delivered once");

        let waiting = pending.close();
        assert_eq!(waiting, vec![(1, "a.txt".to_owned())]);
        assert!(!pending.register(3, "late.txt".into()));
        assert_eq!(pending.take(3), None);
        assert!(
            pending.close().is_empty(),
            "closing again reports nothing twice"
        );
    }

    #[test]
    fn transfer_ids_start_at_a_random_nonzero_value_below_i64_max() {
        let firsts: Vec<u64> = (0..8).map(|_| first_transfer_id()).collect();
        assert!(firsts.iter().all(|&id| (1..1 << 63).contains(&id)));
        assert!(firsts.iter().all(|&id| id != 1));
        assert!(firsts.windows(2).any(|w| w[0] != w[1]), "{firsts:?}");
    }

    #[test]
    fn queued_pairing_failure_stays_with_the_cancelled_attempt() {
        let t = TestEngine::start("queued-pairing-failure");
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let (old, _) = test_support::begin_attempt(t.shared(), true, addr);
        t.shared().attempt_failed(old, &SynkError::PairingClosed);
        t.engine.cancel_pairing_attempt(old);
        let (new, _) = test_support::begin_attempt(t.shared(), true, addr);
        assert_ne!(old, new);
        assert!(matches!(
            &t.drain_events()[..],
            [Event::Error { generation: a, .. }, Event::Disconnected { generation: Some(b), .. }]
                if *a == old && *b == old
        ));
    }

    #[test]
    fn cancelled_attempt_cannot_replace_a_newer_prompt() {
        let t = TestEngine::start("prompt-generation");
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let (old, _) = test_support::begin_attempt(t.shared(), true, addr);
        t.engine.cancel_pairing_attempt(old);
        let (new, _) = test_support::begin_attempt(t.shared(), true, addr);
        assert!(t.shared().register_prompt(new, oneshot::channel().0));
        assert!(!t.shared().register_prompt(old, oneshot::channel().0));
        assert_eq!(lock(&t.shared().pairing).as_ref().map(|p| p.0), Some(new));
    }

    #[test]
    fn cancel_pairing_only_aborts_the_matching_pending_generation_without_user_disconnect() {
        let t = TestEngine::start("cancel-pairing");
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let (generation, task) = test_support::begin_attempt(t.shared(), true, addr);
        t.engine.cancel_pairing_attempt(generation + 1);
        assert!(lock(&t.shared().state).current.is_some());
        t.engine.cancel_pairing_attempt(generation);
        assert!(lock(&t.shared().state).current.is_none());
        wait_until("pairing cancelled", || task.is_finished());
        assert_eq!(t.drain_events(), []);
        let (other, _) = test_support::begin_attempt(t.shared(), false, addr);
        t.engine.cancel_pairing_attempt(other);
        assert!(lock(&t.shared().state).current.is_some());
    }

    /// A Cancel that arrives just as the pairing succeeded leaves the session alone.
    #[test]
    fn cancel_pairing_spares_a_session_that_just_went_live() {
        let t = TestEngine::start("cancel-live");
        t.pin("pc-1", [6; 32]);
        let link = test_link(&t.shared().handle, [6; 32], JOB_QUEUE, 4);
        let addr = SocketAddr::from(([127, 0, 0, 1], 1));
        let (generation, task) = test_support::begin_attempt(t.shared(), true, addr);
        assert!(t.shared().install_link(generation, Arc::clone(&link.link)));
        t.drain_events();
        t.engine.cancel_pairing_attempt(generation);
        assert!(lock(&t.shared().state).current.is_some());
        assert_eq!(t.engine.snapshot().connected_host.as_deref(), Some("PC"));
        assert!(t.engine.send_virtual_key(0x0D, true));
        assert_eq!(t.drain_events(), []);
        assert!(!task.is_finished());
    }

    struct TestEngine {
        engine: Engine,
        root: PathBuf,
    }

    impl TestEngine {
        fn start(tag: &str) -> Self {
            Self::start_with_discovery(tag, None)
        }

        fn start_with_discovery(tag: &str, discovery: Option<Runner>) -> Self {
            let root =
                std::env::temp_dir().join(format!("synk-ffi-eng-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let engine =
                Engine::start_with(&root.join("data"), &root.join("cache"), "Phone", discovery)
                    .unwrap();
            Self { engine, root }
        }

        fn shared(&self) -> &Arc<Shared> {
            &self.engine.shared
        }

        /// A live session over an idle pipe whose host has the certificate `fp`; its interactive
        /// queue holds `hi_queue` frames.
        fn live_link(&self, fp: [u8; 32], hi_queue: usize) -> TestLink {
            if !lock(&self.shared().trust).contains(&fp) {
                self.pin("live-host", fp);
            }
            let link = test_link(&self.shared().handle, fp, JOB_QUEUE, hi_queue);
            assert!(test_support::adopt(self.shared(), &link.link));
            link
        }

        /// `pin` records this address as where the host was last reached.
        fn pin(&self, id: &str, fp: [u8; 32]) {
            lock(&self.shared().trust)
                .pin(id, "Desk", &fp, "10.0.0.2", 41721)
                .unwrap();
        }

        /// Everything queued so far, in order. A sentinel ends the drain so nothing blocks.
        fn drain_events(&self) -> Vec<Event> {
            let events = &self.shared().events;
            events.push(Event::PairingResolved);
            let mut out = Vec::new();
            while let Some(event) = events.wait() {
                if event == Event::PairingResolved {
                    break;
                }
                out.push(event);
            }
            out
        }
    }

    impl Drop for TestEngine {
        fn drop(&mut self) {
            self.engine.shutdown();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn beacon(id: &str, ip: &str, port: u16, version: u8) -> PeerAnnouncement {
        PeerAnnouncement {
            source_ip: ip.parse().unwrap(),
            beacon: synk_core::discovery::DiscoveryBeacon {
                device_id: id.to_owned(),
                device_name: id.to_owned(),
                control_port: port,
            },
            protocol_version: version,
        }
    }

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_beacon_adds_a_row_once_and_our_own_beacon_is_ignored() {
        let t = TestEngine::start("beacon");
        let shared = t.shared();
        let version = synk_core::protocol::PROTOCOL_VERSION;

        shared.host_seen(beacon("pc-1", "10.0.0.2", 41721, version));
        shared.host_seen(beacon(&shared.device_id, "10.0.0.3", 41721, version));
        assert_eq!(t.drain_events(), [Event::HostsChanged]);

        t.pin("pc-1", [1; 32]);
        let json = serde_json::to_value(t.engine.snapshot()).unwrap();
        let rows = json["discovered_hosts"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["device_id"], "pc-1");
        assert_eq!(rows[0]["is_trusted"], true);
        assert_eq!(rows[0]["update_needed"], "");
    }

    /// AC-41 wiring: `host_seen` asks the trust store, so forged ids sent from the paired PC's own
    /// address never evict it.
    #[test]
    fn spoofed_ids_from_the_paired_pcs_address_never_hide_it_from_the_snapshot() {
        let t = TestEngine::start("spoofed-paired");
        let shared = t.shared();
        let version = synk_core::protocol::PROTOCOL_VERSION;
        t.pin("desk", [1; 32]);
        shared.host_seen(beacon("desk", "10.0.0.2", 41721, version));
        for i in 0..crate::hosts::MAX_HOSTS_PER_IP {
            shared.host_seen(beacon(&format!("fake-{i}"), "10.0.0.2", 41721, version));
        }
        let json = serde_json::to_value(t.engine.snapshot()).unwrap();
        let ids: Vec<&str> = json["discovered_hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["device_id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"desk"), "the paired PC is hidden: {ids:?}");
    }

    #[test]
    fn a_host_with_another_protocol_version_is_listed_but_cannot_be_connected() {
        let t = TestEngine::start("version");
        let shared = t.shared();
        let version = synk_core::protocol::PROTOCOL_VERSION;
        shared.host_seen(beacon("old", "10.0.0.2", 41721, version - 1));
        shared.host_seen(beacon("new", "10.0.0.3", 41721, version + 1));
        t.drain_events();
        let json = serde_json::to_value(t.engine.snapshot()).unwrap();
        let mut flags: Vec<(String, String)> = json["discovered_hosts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| {
                (
                    h["device_id"].as_str().unwrap().to_owned(),
                    h["update_needed"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        flags.sort();
        assert_eq!(
            flags,
            [("new".into(), "phone".into()), ("old".into(), "pc".into())]
        );

        t.engine.connect("10.0.0.2", 41721, false);
        t.engine.connect("10.0.0.3", 41721, true);
        let events = t.drain_events();
        assert!(
            matches!(&events[..], [
                Event::Error { code: "protocol", message: older, .. },
                Event::Error { code: "protocol", message: newer, .. },
            ] if older.contains("update Synk on the PC") && newer.contains("update Synk on this phone")),
            "{events:?}"
        );
        assert!(
            lock(&shared.state).current.is_none(),
            "no attempt was started"
        );
    }

    /// Where `TestEngine::pin` says a host was last reached.
    const PINNED_ADDR: SocketAddr =
        SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2)), 41721);

    type Listener = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

    #[test]
    fn discovery_runs_only_while_no_session_is_connected() {
        static STARTED: AtomicU64 = AtomicU64::new(0);
        static LISTENING: AtomicU64 = AtomicU64::new(0);
        struct Listening;
        impl Listening {
            fn new() -> Self {
                LISTENING.fetch_add(1, Ordering::SeqCst);
                Self
            }
        }
        impl Drop for Listening {
            fn drop(&mut self) {
                LISTENING.fetch_sub(1, Ordering::SeqCst);
            }
        }
        fn listener(_: Arc<Shared>) -> Listener {
            Box::pin(async {
                STARTED.fetch_add(1, Ordering::SeqCst);
                let _listening = Listening::new();
                std::future::pending::<()>().await;
            })
        }
        let listening = || LISTENING.load(Ordering::SeqCst);

        let t = TestEngine::start_with_discovery("discovery", Some(listener));
        wait_until("discovery to start", || listening() == 1);

        let _link = t.live_link([1; 32], 4);
        wait_until("discovery to stop on Connected", || listening() == 0);

        t.shared().disconnect();
        wait_until("discovery to restart on Disconnected", || listening() == 1);
        assert_eq!(
            STARTED.load(Ordering::SeqCst),
            2,
            "started once more, not twice"
        );

        t.engine.shutdown();
        wait_until("discovery to stop on shutdown", || listening() == 0);
        assert_eq!(
            STARTED.load(Ordering::SeqCst),
            2,
            "shutdown does not restart it"
        );
    }

    #[test]
    fn the_client_config_is_reused_until_the_pins_change() {
        let t = TestEngine::start("config");
        let shared = t.shared();
        let first = shared.client_config(false).unwrap();
        assert!(Arc::ptr_eq(&first, &shared.client_config(false).unwrap()));
        let pairing = shared.client_config(true).unwrap();
        assert!(Arc::ptr_eq(&pairing, &shared.client_config(true).unwrap()));
        assert!(!Arc::ptr_eq(&first, &pairing));

        t.pin("pc-1", [1; 32]);
        let second = shared.client_config(false).unwrap();
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a new pin rebuilds the pinned config"
        );
        assert!(Arc::ptr_eq(&second, &shared.client_config(false).unwrap()));
        assert!(Arc::ptr_eq(&pairing, &shared.client_config(true).unwrap()));

        lock(&shared.trust)
            .update_endpoint(&[1; 32], "10.0.0.9", 41721)
            .unwrap();
        assert!(Arc::ptr_eq(&second, &shared.client_config(false).unwrap()));

        lock(&shared.trust).remove("pc-1").unwrap();
        assert!(!Arc::ptr_eq(&second, &shared.client_config(false).unwrap()));
    }

    #[test]
    fn forgetting_a_host_ends_its_session_whatever_id_it_announces_and_only_its_session() {
        let t = TestEngine::start("forget-live");
        t.pin("pc-old", [5; 32]);
        t.pin("pc-other", [6; 32]);
        // The host reconnected through its pin under a new device id: the link has no id to compare.
        let _link = t.live_link([5; 32], 4);
        assert_eq!(t.drain_events().len(), 1, "Connected");

        t.engine.forget_host("pc-other").unwrap();
        assert!(
            t.shared().current_link().is_some(),
            "another host's forget leaves it alone"
        );
        assert_eq!(t.drain_events(), []);

        t.engine.forget_host("pc-old").unwrap();
        assert!(t.shared().current_link().is_none());
        assert!(lock(&t.shared().state).current.is_none());
        let events = t.drain_events();
        assert!(
            matches!(&events[..], [Event::Disconnected { code: "user", .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn forgetting_a_host_ends_its_session_even_when_the_trust_file_cannot_be_saved() {
        let t = TestEngine::start("forget-save");
        t.pin("pc-1", [5; 32]);
        let _link = t.live_link([5; 32], 4);
        t.drain_events();
        // A directory where the file belongs makes the atomic rename fail.
        let file = t.root.join("data").join("trusted_hosts.json");
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();

        assert!(t.engine.forget_host("pc-1").is_err());
        assert!(t.shared().current_link().is_none(), "the session is over");
        assert!(
            !lock(&t.shared().trust).contains(&[5; 32]),
            "and the pin is gone for this run"
        );
        let events = t.drain_events();
        assert!(
            matches!(&events[..], [Event::Disconnected { code: "user", .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn forgetting_a_host_drops_a_reconnect_that_is_still_in_flight() {
        let t = TestEngine::start("forget-flight");
        t.pin("pc-1", [5; 32]);
        let (_, task) = test_support::begin_attempt(t.shared(), false, PINNED_ADDR);

        t.engine.forget_host("pc-1").unwrap();
        assert!(lock(&t.shared().state).current.is_none());
        let result = t.shared().handle.block_on(task);
        assert!(
            result.unwrap_err().is_cancelled(),
            "the attempt was aborted"
        );
        let events = t.drain_events();
        assert!(
            matches!(&events[..], [Event::Disconnected { code: "user", .. }]),
            "{events:?}"
        );
    }

    #[test]
    fn forgetting_a_host_leaves_an_attempt_to_another_host_alone() {
        let t = TestEngine::start("forget-other");
        t.pin("pc-a", [5; 32]);
        let other = SocketAddr::from(([10, 0, 0, 77], 41721));
        let (generation, task) = test_support::begin_attempt(t.shared(), false, other);

        t.engine.forget_host("pc-a").unwrap();
        let state = lock(&t.shared().state);
        assert_eq!(
            state.current.as_ref().map(|c| c.generation),
            Some(generation)
        );
        drop(state);
        assert!(!task.is_finished(), "the attempt to the other host goes on");
        assert!(t.drain_events().is_empty(), "and nothing is announced");
    }

    #[test]
    fn forgetting_a_host_leaves_an_attempt_to_pair_alone() {
        let t = TestEngine::start("forget-pairing");
        t.pin("pc-1", [5; 32]);
        let (generation, _task) = test_support::begin_attempt(t.shared(), true, PINNED_ADDR);
        t.engine.forget_host("pc-1").unwrap();
        let state = lock(&t.shared().state);
        assert_eq!(
            state.current.as_ref().map(|c| c.generation),
            Some(generation)
        );
    }

    #[test]
    fn a_host_forgotten_mid_handshake_never_goes_live() {
        let t = TestEngine::start("forget-handshake");
        t.pin("pc-1", [5; 32]);
        let host = test_link(&t.shared().handle, [5; 32], JOB_QUEUE, 4);
        let (generation, _task) = test_support::begin_attempt(t.shared(), false, PINNED_ADDR);
        // The forget lands after the attempt trusted the host and before it goes live.
        lock(&t.shared().trust).remove("pc-1").unwrap();

        assert!(!t.shared().install_link(generation, Arc::clone(&host.link)));
        assert!(t.shared().current_link().is_none());
        assert!(lock(&t.shared().state).current.is_none());
        let events = t.drain_events();
        assert!(
            matches!(
                &events[..],
                [Event::Error {
                    code: "pairing_required",
                    ..
                }]
            ),
            "{events:?}"
        );

        // A host the user just paired is pinned before its link goes live; forgetting it in
        // between is refused the same way, so does not connect it either.
        t.pin("pc-2", [6; 32]);
        let paired = test_link(&t.shared().handle, [6; 32], JOB_QUEUE, 4);
        let (generation, _task) = test_support::begin_attempt(t.shared(), true, PINNED_ADDR);
        lock(&t.shared().trust).remove("pc-2").unwrap();
        assert!(!t
            .shared()
            .install_link(generation, Arc::clone(&paired.link)));
        assert!(t.shared().current_link().is_none());

        t.pin("pc-2", [6; 32]);
        assert!(test_support::adopt(t.shared(), &paired.link));
    }

    fn sent_text(hi_rx: &mut mpsc::Receiver<ControlFrame>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(frame) = hi_rx.try_recv() {
            let ControlFrame::KeyEvent(key) = frame else {
                panic!("not a key event: {frame:?}")
            };
            assert!(key.is_down && key.virtual_key == 0);
            out.push(key.text);
        }
        out
    }

    #[test]
    fn key_text_of_any_length_is_split_at_char_boundaries_in_order() {
        let t = TestEngine::start("key-split");
        assert!(!t.engine.send_key_text("a"), "not connected");
        assert!(!t.engine.send_key_text(""), "not connected");
        let mut host = t.live_link([1; 32], 1024);

        // (text, the byte length of each frame it must become)
        let cases = [
            ("a".to_owned(), vec![1]),
            ("a".repeat(4096), vec![4096]),
            ("a".repeat(4097), vec![4096, 1]),
            ("é".repeat(2049), vec![4096, 2]),
            (
                format!("{}{}", "a".repeat(4095), "😀".repeat(3)),
                vec![4095, 12],
            ),
            ("😀".repeat(3000), vec![4096, 4096, 3808]),
            ("文字".repeat(20_000), [vec![4095; 29], vec![1245]].concat()),
        ];
        for (text, sizes) in cases {
            assert!(t.engine.send_key_text(&text));
            let sent = sent_text(&mut host.hi_rx);
            let lengths: Vec<usize> = sent.iter().map(String::len).collect();
            assert_eq!(lengths, sizes, "{} bytes", text.len());
            assert_eq!(sent.concat(), text, "whole and in order");
        }
        assert!(
            t.engine.send_key_text(""),
            "nothing to send is not a failure"
        );
        assert_eq!(sent_text(&mut host.hi_rx).len(), 0);
    }

    #[test]
    fn key_text_stops_at_the_first_frame_that_cannot_be_queued() {
        let t = TestEngine::start("key-full");
        let mut host = t.live_link([1; 32], 2);
        let text: String = (0..5u8)
            .map(|k| {
                char::from(b'a' + k)
                    .to_string()
                    .repeat(KEY_TEXT_FRAME_BYTES)
            })
            .collect();

        assert!(!t.engine.send_key_text(&text));
        let sent = sent_text(&mut host.hi_rx);
        assert_eq!(
            sent,
            [
                "a".repeat(KEY_TEXT_FRAME_BYTES),
                "b".repeat(KEY_TEXT_FRAME_BYTES)
            ],
            "the frames before the full queue arrived, nothing after it"
        );
    }

    /// An open file nobody else can delete while it is open (Windows only; elsewhere a deleted
    /// file stays readable, so there is nothing to observe).
    fn exclusive_file(path: &Path) -> File {
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(windows)]
        std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
        options.open(path).unwrap()
    }

    #[test]
    fn the_queue_takes_256_transfers_and_closes_the_descriptor_of_every_refused_one() {
        let t = TestEngine::start("queue");
        let host = t.live_link([1; 32], 4);
        let dir = t.root.join("files");
        std::fs::create_dir_all(&dir).unwrap();

        let mut accepted = Vec::new();
        let mut refused = Vec::new();
        for i in 0..300 {
            let path = dir.join(format!("f{i}.bin"));
            let file = exclusive_file(&path);
            if t.engine.send_image(file, 0) {
                accepted.push(path);
            } else {
                refused.push(path);
            }
        }
        assert_eq!((accepted.len(), refused.len()), (256, 44));
        assert_eq!(host.link.pending.close().len(), 256);

        let can_delete = |path: &PathBuf| std::fs::remove_file(path).is_ok();
        if cfg!(windows) {
            assert!(
                refused.iter().all(can_delete),
                "refused descriptors are closed"
            );
            assert!(
                !accepted.iter().any(can_delete),
                "queued descriptors stay open until their turn"
            );
        }
        let TestLink { jobs, .. } = host;
        drop(jobs);
        if cfg!(windows) {
            assert!(
                accepted.iter().all(can_delete),
                "dropping the queue closes them"
            );
        }
    }

    /// A pipe that stays silent until `release` is set, then ends. It counts how many such
    /// pipes are being read at once.
    struct Gate {
        release: Arc<AtomicBool>,
        reading: Arc<std::sync::atomic::AtomicUsize>,
        most: Arc<std::sync::atomic::AtomicUsize>,
        started: bool,
    }

    impl Read for Gate {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            if !self.started {
                self.started = true;
                let now = self.reading.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
            }
            if self.release.load(Ordering::SeqCst) {
                return Ok(0);
            }
            std::thread::sleep(Duration::from_millis(2));
            Err(std::io::ErrorKind::TimedOut.into())
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            if self.started {
                self.reading.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn at_most_two_streams_are_copied_at_a_time_and_the_rest_wait_their_turn() {
        use std::sync::atomic::AtomicUsize;

        let t = TestEngine::start("spools");
        let mut host = t.live_link([1; 32], 4);
        let (release, reading, most) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        for id in 1..=6 {
            let link = Arc::clone(&host.link);
            assert!(link.pending.register(id, "a.bin".into()));
            let permit = link.jobs.clone().try_reserve_owned().unwrap();
            let gate = Gate {
                release: Arc::clone(&release),
                reading: Arc::clone(&reading),
                most: Arc::clone(&most),
                started: false,
            };
            let meta = OutMeta {
                id,
                kind: TransferKind::File,
                name: "a.bin".into(),
            };
            t.shared().spool_later(link, permit, meta, gate);
        }
        wait_until("two copies to start", || {
            reading.load(Ordering::SeqCst) == 2
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(reading.load(Ordering::SeqCst), 2, "the other four wait");

        release.store(true, Ordering::SeqCst);
        let mut queued = Vec::new();
        wait_until("all six to be queued", || {
            while let Ok(job) = host.jobs.try_recv() {
                queued.push(job.id);
            }
            queued.len() == 6
        });
        queued.sort_unstable();
        assert_eq!(queued, [1, 2, 3, 4, 5, 6]);
        assert_eq!(
            most.load(Ordering::SeqCst),
            2,
            "never more than two at once"
        );
    }

    #[test]
    fn shutdown_stops_a_copy_that_never_ends_and_leaves_no_file_behind() {
        use std::sync::atomic::AtomicUsize;

        /// Always has more data; sets its counter to `usize::MAX` when dropped, which is when the copy has ended.
        struct Endless(Arc<AtomicUsize>);
        impl Read for Endless {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                self.0.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1));
                buf[0] = 1;
                Ok(1)
            }
        }
        impl Drop for Endless {
            fn drop(&mut self) {
                self.0.store(usize::MAX, Ordering::SeqCst);
            }
        }
        let reads = Arc::new(AtomicUsize::new(0));

        let t = TestEngine::start("spool-shutdown");
        let host = t.live_link([1; 32], 4);
        let link = Arc::clone(&host.link);
        assert!(link.pending.register(1, "a.bin".into()));
        let permit = link.jobs.clone().try_reserve_owned().unwrap();
        let meta = OutMeta {
            id: 1,
            kind: TransferKind::File,
            name: "a.bin".into(),
        };
        t.shared()
            .spool_later(link, permit, meta, Endless(Arc::clone(&reads)));
        wait_until("the copy to run", || reads.load(Ordering::SeqCst) > 10);

        let started = Instant::now();
        t.engine.shutdown();
        assert!(
            started.elapsed() < Duration::from_millis(900),
            "shutdown did not wait for the copy: {:?}",
            started.elapsed()
        );
        wait_until("the copy to stop", || {
            reads.load(Ordering::SeqCst) == usize::MAX
        });
        let outgoing = t.root.join("cache").join("outgoing");
        assert_eq!(std::fs::read_dir(outgoing).map_or(0, Iterator::count), 0);
    }

    /// A provider whose `read` blocks and ignores the session, like a pipe nobody writes to.
    struct Stuck(Arc<AtomicBool>);

    impl Read for Stuck {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            while !self.0.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(0)
        }
    }

    /// Reports when it is dropped; nobody ever reads it here.
    struct Tracked(Arc<AtomicBool>);

    impl Read for Tracked {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Ok(0)
        }
    }

    impl Drop for Tracked {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn stalled_providers_do_not_block_a_send_and_a_waiting_copy_ends_with_its_session() {
        let t = TestEngine::start("stalled");
        let mut host = t.live_link([1; 32], 4);
        let release = Arc::new(AtomicBool::new(false));
        let waiting_dropped = Arc::new(AtomicBool::new(false));
        let spool = |id: u64, source: Box<dyn Read + Send>| {
            let link = Arc::clone(&host.link);
            assert!(link.pending.register(id, "a.bin".into()));
            let permit = link.jobs.clone().try_reserve_owned().unwrap();
            let meta = OutMeta {
                id,
                kind: TransferKind::File,
                name: "a.bin".into(),
            };
            t.shared().spool_later(link, permit, meta, source);
        };
        // Two stuck providers hold both copy slots; the third copy waits for one.
        spool(1, Box::new(Stuck(Arc::clone(&release))));
        spool(2, Box::new(Stuck(Arc::clone(&release))));
        std::thread::sleep(Duration::from_millis(100));
        spool(3, Box::new(Tracked(Arc::clone(&waiting_dropped))));

        // A file of known size is queued all the same.
        let path = t.root.join("known.png");
        std::fs::create_dir_all(&t.root).unwrap();
        std::fs::write(&path, b"data").unwrap();
        assert!(t.engine.send_image(File::open(&path).unwrap(), 0));
        let job = host.jobs.try_recv().expect("the known file is queued");
        assert_eq!(job.total, 4);
        assert!(!waiting_dropped.load(Ordering::SeqCst));
        t.drain_events();

        // The session ends while both slots are still held: the waiting copy gives up at once.
        t.shared().disconnect();
        wait_until("the waiting copy to be dropped", || {
            waiting_dropped.load(Ordering::SeqCst)
        });
        let events = t.drain_events();
        let reported = |id: u64| {
            events
                .iter()
                .filter(|e| matches!(e, Event::TransferStatus { transfer_id, state: "failed", .. } if *transfer_id == id))
                .count()
        };
        assert_eq!(reported(3), 1, "{events:?}");
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn zero_timestamp_or_zero_delta_packets_do_not_pollute_touch_to_wire() {
        let t = TestEngine::start("touch-to-wire");
        let host = t.live_link([1; 32], 4);
        // Ensure monotonic_nanos() is well above zero so recording event_nanos == 0 would stand out.
        std::thread::sleep(Duration::from_millis(20));

        assert!(t.engine.send_pointer(0, 0, 0, 0, 0, 0));
        assert!(t.engine.send_pointer(0, 0, 0, 0, monotonic_nanos(), 0));
        assert!(t.engine.send_pointer(8, 0, 0, 0, 0, 0));
        assert_eq!(
            host.link
                .pointer
                .telemetry
                .packets_sent
                .load(Ordering::Relaxed),
            3,
            "synthetic packets still transmit"
        );
        assert_eq!(t.shared().telemetry.touch_to_wire.percentile_us(50), 0);
        assert_eq!(t.shared().telemetry.touch_to_wire.percentile_us(99), 0);

        assert!(t.engine.send_pointer(8, 0, 0, 0, monotonic_nanos(), 0));
        assert_eq!(
            host.link
                .pointer
                .telemetry
                .packets_sent
                .load(Ordering::Relaxed),
            4
        );
        assert!(t.shared().telemetry.touch_to_wire.percentile_us(99) < 10_000);
    }

    /// AC-31 (HOSTILE-1, contract 7): beacons from loopback (`127.0.0.1`, `::1`, `::ffff:127.0.0.1`)
    /// and from the phone's own addresses are dropped before `HostList`; a real LAN beacon is listed.
    #[test]
    fn beacons_from_loopback_and_own_addresses_are_dropped_before_host_list() {
        use synk_core::discovery::DiscoveryBeacon;
        use synk_core::protocol::PROTOCOL_VERSION;

        let t = TestEngine::start("beacon-self-filter");
        lock(&t.shared().local_addrs).set_override(vec![
            "192.168.1.50".parse().unwrap(),
            "fe80::50".parse().unwrap(),
        ]);
        let make = |id: &str, name: &str, ip: &str| PeerAnnouncement {
            source_ip: ip.parse().unwrap(),
            beacon: DiscoveryBeacon {
                device_id: id.to_owned(),
                device_name: name.to_owned(),
                control_port: 41721,
            },
            protocol_version: PROTOCOL_VERSION,
        };
        t.shared().host_seen(make("lo4", "Loop4", "127.0.0.1"));
        t.shared().host_seen(make("lo6", "Loop6", "::1"));
        t.shared()
            .host_seen(make("lomap", "LoopMapped", "::ffff:127.0.0.1"));
        t.shared().host_seen(make("own4", "Own4", "192.168.1.50"));
        t.shared().host_seen(make("own6", "Own6", "fe80::50"));
        t.shared()
            .host_seen(make("ownmap", "OwnMapped", "::ffff:192.168.1.50"));
        t.shared().host_seen(make("lan", "Real PC", "192.168.1.20"));

        let snap = t.engine.snapshot();
        let ids: Vec<&str> = snap
            .discovered_hosts
            .iter()
            .map(|h| h.device_id.as_str())
            .collect();
        assert_eq!(
            ids,
            ["lan"],
            "loopback and own-address beacons must be dropped: {ids:?}"
        );
    }
}
