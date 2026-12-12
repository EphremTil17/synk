//! The daemon's long-running loops: discovery beacons, the mTLS control server with its sessions,
//! clipboard forwarding and the housekeeping tick.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use synk_core::crypto::random_bytes;
use synk_core::discovery::{DiscoveryBeacon, DiscoverySocket};
use synk_core::host_input::{HostInputProcessor, InputSink, SendInputSink};
use synk_core::protocol::{ClipboardTextFrame, ControlFrame, TransferKind};
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, LocalInfo, Role, Session, SessionEnd, SessionHandles,
};
use synk_core::transfer::{
    for_receiver, for_sender, OnEvent, OutgoingFile, TransferEvent, TransferSender, TransferState,
    RECEIVE_QUEUE_FRAMES,
};
use synk_core::transport::{accept_mtls, MtlsPeerStream, UdpInputReceiver};
use synk_core::{SynkError, SynkResult};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio::time::{interval, interval_at, MissedTickBehavior};
use tracing::{debug, error, info, warn};

use super::foreground::{foreground_window, window_is_elevated, ElevatedNotice, ForegroundWatch};
use super::input::{read_pointer_settings, spawn_input_thread, PointerSettings};
use super::net::BroadcastTargets;
use super::pairing::HostPrompt;
use super::sessions::{ActiveSession, ImageOutbox};
use super::transfers::{
    spawn_lanes, ClipboardWriter, LaneControl, LaneQueues, SystemClipboard, WorkItem, MB,
};
use super::{lock, wifi, DaemonState, Notice};
use crate::clipboard::monitor::spawn_clipboard_listener;
use crate::clipboard::{LocalClipboardItem, WindowsClipboard};
use crate::files::{sweep_partials, volume_of, FreeSpace, PARTIAL_MAX_AGE};
use crate::notify::Notifier;

/// Connections that may be in the handshake at the same time; further ones are closed at once.
const MAX_CONCURRENT_HANDSHAKES: usize = 4;

/// How many of those one source address may hold, so a single LAN host cannot take every slot
/// from the paired phone.
const MAX_HANDSHAKES_PER_IP: usize = 2;

/// Frames the session task may queue for a lane before it waits for it: twice the engine's
/// `RECEIVE_QUEUE_FRAMES` (one credit window of chunks and the offers around it), so the phone's
/// sender runs out of credit long before a lane's queue fills, and the session task never waits
/// on file data however slow the disk is.
const LANE_QUEUE: usize = 2 * RECEIVE_QUEUE_FRAMES;

/// Commits running at once on a session's files lane.
const COMMIT_THREADS: usize = 8;

/// How often progress gathered for the transfer list is looked at (each row is still shown at
/// most four times a second).
const TRANSFER_EVENTS_EVERY: Duration = Duration::from_millis(125);

/// How often stale partial downloads are looked for while Synk runs.
const SWEEP_EVERY: Duration = Duration::from_hours(1);

const DISCOVERY_INTERVAL: Duration = Duration::from_secs(2);

/// How often a blocked-input notice may reach the activity list.
const INPUT_BLOCKED_NOTICE_EVERY: Duration = Duration::from_secs(30);

/// How often a connected phone's live figures (RTT, packets) are pushed to the UI: the keepalive
/// pings, and so the Pongs that update the RTT, come every 2 s. The first push comes sooner, so
/// the connect-time figures are soon replaced by real ones.
const TELEMETRY_EVERY: Duration = Duration::from_secs(2);
const TELEMETRY_FIRST: Duration = Duration::from_secs(1);

/// How long the sender of a clipboard image waits for the phone's verdict on it, from the moment
/// the image is queued.
const IMAGE_VERDICT_WAIT: Duration = Duration::from_secs(60);

/// Input that arrived within this long counts as flowing.
const INPUT_FLOWING: Duration = Duration::from_secs(5);

/// Where the daemon listens. Production listens on every interface; tests pass loopback addresses
/// (port 0) and `discovery_port: None`.
pub(crate) struct Listen {
    pub control: SocketAddr,
    pub input: SocketAddr,
    /// UDP port of the discovery beacon; `None` turns discovery off.
    pub discovery_port: Option<u16>,
}

impl Listen {
    pub(crate) fn from_config(net: &synk_core::config::NetworkConfig) -> Self {
        let any = |port| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
        Self {
            control: any(net.control_port),
            input: any(net.input_udp_port),
            discovery_port: Some(synk_core::discovery::DEFAULT_DISCOVERY_PORT),
        }
    }
}

/// Which parts of the daemon touch the real system. Production runs all of them; tests turn them
/// off so a test run never switches the WLAN adapter, watches or reads the user's clipboard,
/// injects input into the desktop, writes the clipboard or shows a notification.
pub(crate) struct Services {
    /// Put the Wi-Fi adapter into streaming mode while input flows.
    pub wlan_streaming: bool,
    /// Forward local clipboard changes to the phone.
    pub clipboard_forwarding: bool,
    /// Watch the window in front for an elevated process.
    pub watch_foreground: bool,
    /// Where each session's input events go.
    pub input_sink: Box<dyn Fn() -> Box<dyn InputSink> + Send + Sync>,
    /// Where text and images from the phone are written.
    pub clipboard: Arc<dyn ClipboardWriter>,
    /// Told about every file and image that arrives.
    pub notifier: Arc<dyn Notifier>,
    /// Where the Windows pointer settings come from.
    pub pointer_settings: PointerSettings,
    /// Threads committing received files, per session.
    pub commit_threads: usize,
    /// Extra time every received chunk takes to write (a slow disk, in tests).
    pub write_delay: Duration,
    /// Which volume holds the save root and how much room it has (a full disk, in tests).
    pub free_space: FreeSpace,
}

impl Services {
    /// The real thing: Wi-Fi streaming mode, clipboard forwarding, `SendInput`, the clipboard and
    /// `notifier` (Windows notifications).
    pub(crate) fn system(clipboard: WindowsClipboard, notifier: Arc<dyn Notifier>) -> Self {
        Self {
            wlan_streaming: true,
            clipboard_forwarding: true,
            watch_foreground: true,
            input_sink: Box::new(|| Box::new(SendInputSink)),
            clipboard: Arc::new(SystemClipboard(clipboard)),
            notifier,
            pointer_settings: read_pointer_settings,
            commit_threads: COMMIT_THREADS,
            write_delay: Duration::ZERO,
            free_space: Arc::new(volume_of),
        }
    }

    /// No system side effects; input goes to the sinks `make_sink` returns, the clipboard is only
    /// sanitized into, and notifications are not shown.
    #[cfg(test)]
    pub(crate) fn isolated(
        make_sink: impl Fn() -> Box<dyn InputSink> + Send + Sync + 'static,
    ) -> Self {
        Self {
            wlan_streaming: false,
            clipboard_forwarding: false,
            watch_foreground: false,
            input_sink: Box::new(make_sink),
            clipboard: Arc::new(super::transfers::SanitizeOnly::default()),
            notifier: Arc::new(crate::notify::Silent),
            pointer_settings: super::input::untouched_settings,
            commit_threads: COMMIT_THREADS,
            write_delay: Duration::ZERO,
            free_space: Arc::new(volume_of),
        }
    }
}

/// What `start` bound and spawned.
pub(crate) struct Started {
    pub control_addr: SocketAddr,
    /// `None` when the input port could not be bound; the daemon then refuses control connections.
    pub input: Option<(SocketAddr, JoinHandle<()>)>,
}

/// Spawn the daemon's loops on the listen addresses from the config, then queue `send` (the
/// paths Synk was started with by Send to). Call from inside the tokio runtime.
pub(crate) fn spawn_daemon_loops(state: Arc<DaemonState>, send: Vec<std::path::PathBuf>) {
    let listen = Listen::from_config(&state.config_snapshot().network);
    tokio::spawn(async move {
        let services = Services::system(state.clipboard.clone(), state.notifier());
        match start(Arc::clone(&state), listen, services).await {
            Ok(started) => info!(
                control = %started.control_addr,
                input = ?started.input.as_ref().map(|(addr, _)| addr),
                "daemon listening"
            ),
            Err(err) => error!(error = %err, "could not start the control server"),
        }
        if !send.is_empty() {
            let sent = tokio::task::spawn_blocking(move || state.send_paths(&send, true)).await;
            if let Ok(Err(err)) = sent {
                warn!(error = %err, "could not send what Explorer passed");
            }
        }
    });
}

/// Bind the control and input sockets (the input socket stays bound for the daemon's lifetime) and
/// spawn the daemon's loops: the input thread, discovery, the mTLS control server, clipboard
/// forwarding and housekeeping. A socket that cannot be bound is reported to the UI
/// (`listen_error`) and the activity list.
pub(crate) async fn start(
    state: Arc<DaemonState>,
    listen: Listen,
    services: Services,
) -> SynkResult<Started> {
    let listener = match TcpListener::bind(listen.control).await {
        Ok(listener) => listener,
        Err(err) => {
            error!(addr = %listen.control, error = %err, "could not bind the control port");
            state.set_listen_error(format!(
                "Could not listen on TCP port {}: {err}",
                listen.control.port()
            ));
            return Err(err.into());
        }
    };
    let control_addr = listener.local_addr()?;
    let input = bind_input(&state, listen.input, services.pointer_settings);

    sweep_partials(&state.current_save_root(), PARTIAL_MAX_AGE);
    state.set_notifier(Arc::clone(&services.notifier));
    tokio::spawn(run_transfer_events(Arc::clone(&state)));

    if let Some(port) = listen.discovery_port {
        tokio::spawn(run_discovery_broadcaster(Arc::clone(&state), port));
    }
    if services.clipboard_forwarding {
        tokio::spawn(run_clipboard_forwarder(Arc::clone(&state)));
    }
    tokio::spawn(run_housekeeping(
        Arc::clone(&state),
        services.wlan_streaming,
        services.watch_foreground,
    ));
    tokio::spawn(serve(state, listener, Arc::new(services)));
    Ok(Started {
        control_addr,
        input,
    })
}

/// Bind the input socket and start the thread that reads it. On failure the daemon records why
/// (the input port stays 0, so no control connection is accepted) and carries on without input.
fn bind_input(
    state: &DaemonState,
    addr: SocketAddr,
    pointer_settings: PointerSettings,
) -> Option<(SocketAddr, JoinHandle<()>)> {
    let started = UdpInputReceiver::bind(addr)
        .map_err(|err| err.to_string())
        .and_then(|receiver| {
            let bound = receiver.local_addr().map_err(|err| err.to_string())?;
            let thread = spawn_input_thread(receiver, Arc::clone(&state.input), pointer_settings)
                .map_err(|err| err.to_string())?;
            Ok((bound, thread))
        });
    match started {
        Ok((bound, thread)) => {
            state.input.set_port(bound.port());
            Some((bound, thread))
        }
        Err(err) => {
            error!(%addr, error = %err, "could not bind the UDP input port");
            state.set_listen_error(format!(
                "Could not open UDP input port {}: {err}. Phones cannot connect until it is free.",
                addr.port()
            ));
            None
        }
    }
}

async fn run_discovery_broadcaster(state: Arc<DaemonState>, port: u16) {
    let socket = match DiscoverySocket::bind(port) {
        Ok(s) => s,
        Err(err) => {
            warn!(port, error = %err, "could not bind LAN discovery UDP port");
            return;
        }
    };
    info!(port, "LAN discovery beacon broadcaster running");

    let mut targets = BroadcastTargets::default();
    let mut ticker = interval(DISCOVERY_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        // A host that cannot take input would only advertise itself to phones that must fail.
        if state.sessions.is_active() || state.input.port() == 0 {
            continue;
        }
        let beacon = {
            let cfg = super::read_lock(&state.config);
            DiscoveryBeacon {
                device_id: cfg.device.id.clone(),
                device_name: cfg.device.name.clone(),
                control_port: cfg.network.control_port,
            }
        };
        if targets.needs_refresh(Instant::now()) {
            let listed = tokio::task::spawn_blocking(move || super::net::broadcast_targets(port))
                .await
                .unwrap_or_default();
            targets.replace(listed, Instant::now());
        }
        let sent = if targets.targets().is_empty() {
            socket.broadcast(&beacon).await
        } else {
            socket.broadcast_to(&beacon, targets.targets()).await
        };
        if let Err(err) = sent {
            debug!(error = %err, "LAN beacon broadcast skipped");
            targets.invalidate();
        }
    }
}

/// The handshake slots: a global cap, and a cap per source address inside it.
struct HandshakeSlots {
    permits: Arc<Semaphore>,
    held_by: Mutex<Vec<IpAddr>>,
}

/// A handshake slot; the slot is free again when this is dropped.
struct HandshakeSlot {
    slots: Arc<HandshakeSlots>,
    ip: IpAddr,
    _permit: OwnedSemaphorePermit,
}

impl HandshakeSlots {
    fn new(total: usize) -> Arc<Self> {
        Arc::new(Self {
            permits: Arc::new(Semaphore::new(total)),
            held_by: Mutex::new(Vec::with_capacity(total)),
        })
    }

    /// A slot for a handshake with `ip`, or `None` when the global cap or the per-address cap is reached.
    fn acquire(self: &Arc<Self>, ip: IpAddr) -> Option<HandshakeSlot> {
        let ip = ip.to_canonical();
        let mut held_by = lock(&self.held_by);
        if held_by.iter().filter(|held| **held == ip).count() >= MAX_HANDSHAKES_PER_IP {
            return None;
        }
        let permit = Arc::clone(&self.permits).try_acquire_owned().ok()?;
        held_by.push(ip);
        Some(HandshakeSlot {
            slots: Arc::clone(self),
            ip,
            _permit: permit,
        })
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut held_by = lock(&self.slots.held_by);
        if let Some(at) = held_by.iter().position(|held| *held == self.ip) {
            held_by.swap_remove(at);
        }
    }
}

/// Accept connections until the listener fails for good.
pub(super) async fn serve(state: Arc<DaemonState>, listener: TcpListener, services: Arc<Services>) {
    let slots = HandshakeSlots::new(MAX_CONCURRENT_HANDSHAKES);
    loop {
        let (tcp, remote) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                warn!(error = %err, "accepting a control connection failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // Without its input socket a phone could pair and connect but never move the pointer:
        // refuse before any TLS, SAS or pin happens.
        if state.input.port() == 0 {
            debug!(%remote, "the UDP input port is not bound; refusing the connection");
            continue;
        }
        let Some(slot) = slots.acquire(remote.ip()) else {
            if state.notice_due(Notice::HandshakeCapacity) {
                warn!(%remote, "too many handshakes in progress; refusing connections");
                state.push_activity(
                    "error",
                    "Too many connection attempts at once; some were refused",
                );
            } else {
                debug!(%remote, "too many handshakes in progress; closing the connection");
            }
            continue;
        };
        tokio::spawn(handle_connection(
            Arc::clone(&state),
            Arc::clone(&services),
            tcp,
            remote,
            slot,
        ));
    }
}

async fn handle_connection(
    state: Arc<DaemonState>,
    services: Arc<Services>,
    tcp: TcpStream,
    remote: SocketAddr,
    handshake_slot: HandshakeSlot,
) {
    let (stream, outcome) = match establish(&state, tcp).await {
        Ok(established) => established,
        Err(err) => {
            report_handshake_failure(&state, remote, &err);
            return;
        }
    };
    drop(handshake_slot);
    run_session(state, services, stream, outcome, remote.ip()).await;
}

/// TLS accept, then the shared handshake (Hello exchange, SAS when needed), then pin if paired.
async fn establish(
    state: &Arc<DaemonState>,
    tcp: TcpStream,
) -> SynkResult<(MtlsPeerStream, HandshakeOutcome)> {
    let tls = state.server_config()?;
    let mut stream = accept_mtls(tcp, tls).await?;

    let trusted = super::read_lock(&state.trust_store).contains(&stream.peer_fingerprint());
    // One untrusted handshake at a time: each one that gets as far as the code is a guess.
    let _attempt = if trusted {
        None
    } else {
        Some(
            state
                .pairing
                .try_begin_attempt()
                .ok_or_else(|| SynkError::Transport("another pairing attempt is running".into()))?,
        )
    };
    let local = {
        let cfg = super::read_lock(&state.config);
        LocalInfo {
            device_id: cfg.device.id.clone(),
            device_name: cfg.device.name.clone(),
            udp_port: state.input.port(),
        }
    };
    let prompt = HostPrompt {
        state: Arc::clone(state),
    };
    let outcome = handshake(
        &mut stream,
        Role::Host,
        &local,
        trusted,
        state.identity.fingerprint_sha256,
        &prompt,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            // Close the window while this attempt still holds the only slot, so no other
            // untrusted connection can slip in between the end of it and the close.
            if matches!(
                err,
                SynkError::PairingRejected | SynkError::PairingFailed(_)
            ) {
                state.pairing.close_mode();
            }
            return Err(err);
        }
    };
    if outcome.paired_now {
        state.pin_peer(
            outcome.peer_id.clone(),
            outcome.peer_name.clone(),
            outcome.peer_fp,
        )?;
    }
    Ok((stream, outcome))
}

/// Report a handshake that did not end in a session. Anyone on the LAN can cause these, so every
/// visible report and warn line is limited to one per kind per `NOTICE_EVERY`; the rest is debug.
fn report_handshake_failure(state: &DaemonState, remote: SocketAddr, err: &SynkError) {
    match err {
        SynkError::PairingRejected | SynkError::PairingFailed(_) => {
            // The pairing window is already closed (`establish`): one guess per window.
            if state.notice_due(Notice::PairingFailed) {
                info!(%remote, error = %err, "pairing did not complete");
                state.push_activity("pair", "Pairing cancelled or failed");
            } else {
                debug!(%remote, error = %err, "pairing did not complete");
                state.notify_ui();
            }
        }
        SynkError::ProtocolVersion(_) => {
            if state.notice_due(Notice::IncompatibleVersion) {
                warn!(%remote, error = %err, "peer runs an incompatible Synk version");
                state.push_activity("error", "A device runs an incompatible Synk version");
            } else {
                debug!(%remote, error = %err, "peer runs an incompatible Synk version");
            }
        }
        SynkError::PeerMismatch => {
            if state.notice_due(Notice::UntrustedDevice) {
                info!(%remote, "refused a device that is not paired");
                state.push_activity("error", "Rejected an untrusted device");
            } else {
                debug!(%remote, "refused a device that is not paired");
            }
        }
        SynkError::HandshakeRejected => debug!(%remote, "the peer rejected this PC"),
        _ => debug!(%remote, error = %err, "connection ended before the handshake finished"),
    }
}

/// Removes a session from every shared place on every way out of `run_session`, including a panic:
/// it stops accepting its input, releases whatever it still holds down and clears the connected
/// peer. Only the newest session may do the latter, so a stale teardown never disturbs a
/// replacement. Incoming transfers end with the session's lanes, which keep their partial files
/// for a resume; outgoing ones wait for the next session.
struct SessionGuard {
    state: Arc<DaemonState>,
    session: Arc<ActiveSession>,
}

impl SessionGuard {
    /// Take the session out of the daemon. True when it was still the current session. Safe to
    /// call again: only the first call does anything.
    fn teardown(&self) -> bool {
        let generation = self.session.generation;
        self.state.input.unpublish(generation);
        lock(&self.session.processor).release_all();
        self.session.closed.close();
        let was_current = self.state.sessions.unregister(generation);
        if was_current {
            self.state.notify_ui();
        }
        was_current
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.teardown();
    }
}

async fn run_session(
    state: Arc<DaemonState>,
    services: Arc<Services>,
    stream: MtlsPeerStream,
    outcome: HandshakeOutcome,
    ip: IpAddr,
) {
    let (reader, writer) = stream.into_split();
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        rtt_us,
        mut closed,
    } = Session::start(reader, writer);

    let processor = Arc::new(Mutex::new(HostInputProcessor::new((services.input_sink)())));
    let generation = state
        .input
        .publish(ip, &outcome.udp_key, Arc::clone(&processor));
    let images = Arc::new(ImageOutbox::default());
    let transfers = TransferSender::start(
        bulk.clone(),
        state.send_events(image_events(Arc::clone(&state), Arc::clone(&images))),
    );
    let (clip_lane, clip) = mpsc::channel(LANE_QUEUE);
    let (files_lane, files) = mpsc::channel(LANE_QUEUE);
    let (files_control, files_controls) = LaneControl::new(files_lane.clone());
    let session = Arc::new(ActiveSession {
        generation,
        device_id: outcome.peer_id,
        device_name: outcome.peer_name,
        ip,
        peer_fp: outcome.peer_fp,
        closed: closed.clone(),
        bulk,
        transfers,
        files_lane,
        files_control,
        rtt_us,
        processor,
        images,
    });
    let turned_away = state.sessions.register(Arc::clone(&session));
    let guard = SessionGuard {
        state: Arc::clone(&state),
        session: Arc::clone(&session),
    };
    let mut took_over_from = None;
    if let Some(loser) = turned_away {
        if Arc::ptr_eq(&loser, &session) {
            // A newer session registered first: this one never became current.
            loser.closed.close();
            debug!(device = %session.device_name, "turned away: a newer session is current");
            drop(guard);
            return;
        }
        if loser.peer_fp == session.peer_fp {
            // The same device came back (a Wi-Fi blip): it should reconnect if this ends too.
            loser.closed.close();
        } else {
            // Another device took over: tell the old one, so it does not reconnect and evict this
            // one in turn.
            loser.closed.close_orderly();
            took_over_from = Some(loser.device_name.clone());
        }
    }
    info!(device = %session.device_name, %ip, "session established");
    let news = match took_over_from {
        Some(old) => format!("{} took over from {old}", session.device_name),
        None => format!("Connected to {}", session.device_name),
    };
    state.push_activity("connect", news);

    tokio::spawn(send_clipboard_images(
        Arc::clone(&state),
        Arc::clone(&session),
    ));
    spawn_lanes(
        &state,
        &services,
        &hi,
        &state.receive_events(generation, session.device_name.clone()),
        LaneQueues {
            clip,
            files,
            files_controls,
        },
    );
    state.on_session_started(&session);
    let mut router = Router::default();

    let mut telemetry = interval_at(
        tokio::time::Instant::now() + TELEMETRY_FIRST,
        TELEMETRY_EVERY,
    );
    telemetry.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            frame = incoming.recv() => match frame {
                Some(frame) => handle_frame(&state, &session, &clip_lane, &mut router, frame).await,
                None => break,
            },
            _ = telemetry.tick() => state.notify_ui(),
        }
    }
    let end = closed.wait().await;
    let was_current = guard.teardown();
    drop(guard);
    state.on_session_ended(generation);
    match &*end {
        SessionEnd::Closed => info!(device = %session.device_name, "session closed"),
        SessionEnd::Timeout => {
            warn!(device = %session.device_name, "peer went silent; session dropped");
        }
        SessionEnd::Error(err) => {
            info!(device = %session.device_name, error = %err, "session ended");
        }
        SessionEnd::PeerEnded => info!(device = %session.device_name, "peer ended the session"),
    }
    // A session that was replaced is not news: the replacement's "Connected" is the latest word.
    if was_current {
        state.push_activity(
            "disconnect",
            format!("Disconnected from {}", session.device_name),
        );
    }
}

/// Which incoming transfers are clipboard images, so their frames go to the clipboard lane.
#[derive(Default)]
struct Router {
    images: HashSet<u64>,
}

impl Router {
    /// The lane for a `Transfer*` frame: clipboard images within the clipboard limit go with
    /// clipboard text (keeping their order), everything else to the files lane.
    fn clip_lane_takes(&mut self, state: &DaemonState, frame: &ControlFrame) -> bool {
        match frame {
            ControlFrame::TransferOffer {
                transfer_id,
                kind: TransferKind::ClipboardImage,
                size,
                ..
            } if *size <= u64::from(state.clipboard_config().max_image_mb) * MB => {
                self.images.insert(*transfer_id);
                true
            }
            ControlFrame::TransferChunk { transfer_id, .. } => self.images.contains(transfer_id),
            ControlFrame::TransferComplete { transfer_id, .. }
            | ControlFrame::TransferStop { transfer_id, .. } => self.images.remove(transfer_id),
            _ => false,
        }
    }
}

/// Handle one frame from the phone. Keys are handled here and now; everything else is routed to
/// its lane before any work. A failure is the frame's own problem: it is logged or answered with
/// a `TransferResult`, and the session carries on.
async fn handle_frame(
    state: &Arc<DaemonState>,
    session: &ActiveSession,
    clip_lane: &mpsc::Sender<WorkItem>,
    router: &mut Router,
    frame: ControlFrame,
) {
    match frame {
        ControlFrame::KeyEvent(key) => {
            state.input.note_key();
            let enabled = state.input.enabled();
            lock(&session.processor).key_event(&key.text, key.virtual_key, key.is_down, enabled);
        }
        ControlFrame::ClipboardText(ClipboardTextFrame { text, sensitive }) => {
            let _ = clip_lane
                .send(WorkItem::ClipboardText { text, sensitive })
                .await;
        }
        // Answers to what this PC sends go to its sender, the phone's transfers to a lane; a
        // stop may be either.
        frame if for_receiver(&frame) => {
            if for_sender(&frame) {
                session.transfers.handle(frame.clone());
            }
            let lane = if router.clip_lane_takes(state, &frame) {
                clip_lane
            } else {
                &session.files_lane
            };
            let _ = lane.send(WorkItem::Transfer(frame)).await;
        }
        frame if for_sender(&frame) => session.transfers.handle(frame),
        other => debug!(frame = other.kind_name(), "ignoring unexpected frame"),
    }
}

/// Show transfer progress (at most four times a second per row), write the list when it changed,
/// and now and then clear partial downloads nobody came back for and what deletes left for later
/// (once soon after start too).
pub(super) async fn run_transfer_events(state: Arc<DaemonState>) {
    let mut ticker = interval(TRANSFER_EVENTS_EVERY);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut last_sweep = Instant::now();
    let later = Arc::clone(&state);
    tokio::task::spawn_blocking(move || later.retry_cleanups());
    loop {
        ticker.tick().await;
        state.flush_transfers();
        if last_sweep.elapsed() >= SWEEP_EVERY {
            last_sweep = Instant::now();
            let root = state.current_save_root();
            let later = Arc::clone(&state);
            tokio::task::spawn_blocking(move || {
                sweep_partials(&root, PARTIAL_MAX_AGE);
                later.retry_cleanups();
            });
        }
    }
}

/// What the session's sender reports about the clipboard images it sends: the phone's verdict
/// (or stop) settles the image in flight, and a refusal is worth an activity entry unless this PC
/// cancelled the image itself.
fn image_events(state: Arc<DaemonState>, images: Arc<ImageOutbox>) -> OnEvent {
    Arc::new(move |event| {
        let TransferEvent::State {
            transfer_id,
            state: outcome,
            by_peer,
        } = event
        else {
            return;
        };
        if !outcome.is_final() {
            return;
        }
        images.settle(transfer_id);
        if let TransferState::Failed(reason) = outcome {
            if by_peer && !images.was_cancelled(transfer_id) {
                warn!(transfer_id, %reason, "the phone did not accept what we sent");
                state.push_activity("error", format!("Phone declined a transfer: {reason}"));
            }
        }
    })
}

/// Sends clipboard images queued in the session's outbox, one transfer at a time. An image the
/// phone refuses or cancels, or that a newer clipboard item supersedes, stops being sent at once;
/// the next one goes out once the phone has given its verdict on this one.
async fn send_clipboard_images(state: Arc<DaemonState>, session: Arc<ActiveSession>) {
    let mut closed = session.closed.clone();
    loop {
        tokio::select! {
            () = session.images.wake.notified() => {}
            _ = closed.wait() => return,
        }
        while let Some((id, png)) = session.images.start_next(|| state.next_transfer_id()) {
            let image = OutgoingFile::file(
                id,
                TransferKind::ClipboardImage,
                random_bytes(),
                "clipboard.png",
                Arc::new(png),
            );
            if !session.transfers.send(image) {
                session.images.end();
                return;
            }
            tokio::select! {
                () = session.images.settled(id) => {}
                () = tokio::time::sleep(IMAGE_VERDICT_WAIT) => {
                    debug!(transfer_id = id, "no verdict on the clipboard image");
                }
                _ = closed.wait() => return,
            }
            if session.images.was_cancelled(id) {
                // A newer clipboard item replaced this image: the stop goes out here, in order
                // behind whatever of the image was already queued.
                session.transfers.stop(id, false).wait().await;
            }
            session.images.end();
        }
    }
}

/// Forward local clipboard changes to the phone: nothing is read unless a session is active and
/// sending is enabled. The clipboard is read off the async threads.
async fn run_clipboard_forwarder(state: Arc<DaemonState>) {
    let changed = spawn_clipboard_listener();
    loop {
        changed.notified().await;
        let Some(session) = state.sessions.current() else {
            continue;
        };
        let cfg = state.clipboard_config();
        if !cfg.send_enabled {
            continue;
        }
        let clipboard = state.clipboard.clone();
        let max_image_bytes = usize::try_from(cfg.max_image_mb)
            .unwrap_or(usize::MAX)
            .saturating_mul(1024 * 1024);
        let read = tokio::task::spawn_blocking(move || {
            clipboard.read_local_if_new(cfg.allow_images, max_image_bytes)
        })
        .await;
        match read {
            Ok(Some(item)) => forward_item(&session, item).await,
            Ok(None) => {}
            Err(err) => warn!(error = %err, "clipboard read task failed"),
        }
    }
}

/// Send one local clipboard item to the phone. The newest item wins: text replaces any image
/// still waiting or being sent. The image sender cancels the image in flight, and the text goes
/// out behind the cancel on the bulk lane, in order with everything older, so the older image
/// can never land after the newer text.
pub(super) async fn forward_item(session: &ActiveSession, item: LocalClipboardItem) {
    match item {
        LocalClipboardItem::Text { text, sensitive } => {
            let frame = ControlFrame::ClipboardText(ClipboardTextFrame { text, sensitive });
            if let Some(id) = session.images.supersede() {
                // The image sender cancels the image itself; the text goes out behind that cancel.
                let mut closed = session.closed.clone();
                tokio::select! {
                    () = session.images.ended(id) => {}
                    _ = closed.wait() => return,
                }
            }
            // Always the bulk lane, which here carries only clipboard frames: the interactive
            // lane is drained first, so text sent there could overtake an older text or image
            // that is still queued.
            if session.bulk.send(BulkItem::Frame(frame)).await.is_err() {
                debug!("clipboard text not sent: the session is closing");
            }
        }
        LocalClipboardItem::ImagePng(png) => session.images.offer(png),
    }
}

/// Once a second: keep the Wi-Fi adapter in streaming mode while input flows (when `wlan_streaming`
/// is on), and tell the user (rarely) when Windows is refusing injected input or an elevated window
/// in front is swallowing it (when `watch_foreground` is on).
async fn run_housekeeping(state: Arc<DaemonState>, wlan_streaming: bool, watch_foreground: bool) {
    let mut ticker = interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut streaming = wlan_streaming.then(wifi::MediaStreaming::default);
    let mut blocked = BlockedInputNotice::default();
    let mut foreground = ForegroundWatch::default();
    let mut elevated_notice = ElevatedNotice::default();
    loop {
        ticker.tick().await;

        let session = state.sessions.current();
        let on = streaming.as_ref().is_some_and(wifi::MediaStreaming::is_on);
        let want = wifi::wanted(session.is_some(), state.input.since_last_packet(), on);
        if want != on {
            if let Some(mut wlan) = streaming.take() {
                streaming = tokio::task::spawn_blocking(move || {
                    wlan.set(want);
                    wlan
                })
                .await
                .ok();
            }
        }

        if let Some(session) = session {
            let failures = lock(&session.processor).failures();
            if blocked.should_notify(session.generation, failures) {
                state.push_activity(
                    "input",
                    "Windows blocked remote input (the lock screen or a UAC prompt has focus)",
                );
            }
            if watch_foreground {
                let elevated = foreground.is_elevated(foreground_window(), window_is_elevated);
                let flowing = state
                    .input
                    .since_last_input()
                    .is_some_and(|since| since < INPUT_FLOWING);
                if elevated_notice.should_notify(elevated, flowing) {
                    warn!("input is blocked while an administrator window is in front");
                    state.push_activity(
                        "input",
                        "Input is blocked while an administrator window is in front",
                    );
                }
            }
        }
    }
}

/// Decides when a growing count of refused `SendInput` batches deserves an activity entry.
#[derive(Default)]
struct BlockedInputNotice {
    generation: u64,
    reported: u64,
    last: Option<Instant>,
}

impl BlockedInputNotice {
    fn should_notify(&mut self, generation: u64, failures: u64) -> bool {
        if generation != self.generation {
            *self = Self {
                generation,
                ..Self::default()
            };
        }
        let due = self
            .last
            .is_none_or(|at| at.elapsed() >= INPUT_BLOCKED_NOTICE_EVERY);
        if failures > self.reported && due {
            self.reported = failures;
            self.last = Some(Instant::now());
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_input_notices_are_rate_limited_per_session() {
        let mut notice = BlockedInputNotice::default();
        assert!(!notice.should_notify(1, 0));
        assert!(notice.should_notify(1, 3));
        assert!(
            !notice.should_notify(1, 9),
            "second notice inside the window"
        );
        assert!(notice.should_notify(2, 1), "a new session starts afresh");
    }

    #[test]
    fn one_address_holds_at_most_two_handshake_slots_and_the_total_is_capped() {
        let ip = |last| IpAddr::V4(Ipv4Addr::new(192, 168, 1, last));
        let slots = HandshakeSlots::new(MAX_CONCURRENT_HANDSHAKES);

        let a1 = slots.acquire(ip(10)).expect("first slot for .10");
        let _a2 = slots.acquire(ip(10)).expect("second slot for .10");
        assert!(slots.acquire(ip(10)).is_none(), "a third one for .10");

        // Other addresses are still served, up to the global cap of four.
        let _b = slots.acquire(ip(11)).expect("slot for .11");
        let _c = slots.acquire(ip(12)).expect("slot for .12");
        assert!(slots.acquire(ip(13)).is_none(), "the global cap is four");

        drop(a1);
        assert!(
            slots.acquire(ip(10)).is_some(),
            "a freed slot is usable again"
        );
    }

    #[test]
    fn an_ipv4_mapped_address_counts_as_the_same_source() {
        let slots = HandshakeSlots::new(MAX_CONCURRENT_HANDSHAKES);
        let v4: IpAddr = "192.168.1.10".parse().unwrap();
        let mapped: IpAddr = "::ffff:192.168.1.10".parse().unwrap();
        let _first = slots.acquire(v4).unwrap();
        let _second = slots.acquire(mapped).unwrap();
        assert!(slots.acquire(v4).is_none());
    }
}
