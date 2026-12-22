//! The daemon's long-running loops: discovery beacons, the mTLS control server with its sessions,
//! clipboard forwarding and the housekeeping tick.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use synk_core::crypto::random_bytes;
use synk_core::discovery::{DiscoveryBeacon, DiscoverySocket};
use synk_core::host_input::{HostInputProcessor, InputSink, SendInputSink};
use synk_core::protocol::{ClipboardTextFrame, ControlFrame, TransferKind, FEATURE_USER_INITIATED};
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, HostNotifier, LocalInfo, Role, Session, SessionEnd,
    SessionHandles,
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

use super::blocked::{self, block_cause, BlockEpisode, SystemLook, SystemView};
use super::foreground::front_program;
use super::input::{read_pointer_settings, spawn_input_thread, PointerSettings};
use super::net::BroadcastTargets;
use super::network::{self, AdapterWatch};
use super::notepad_notice::{self, FrontProgram};
use super::pairing::HostPrompt;
use super::sessions::{ActiveSession, ImageOutbox, Refusal};
use super::transfers::{
    spawn_lanes, ClipboardWriter, LaneControl, LaneQueues, SystemClipboard, WorkItem, MB,
};
use super::typing::{SystemClock, Typist};
use super::{lock, wifi, DaemonState, NetworkReader, Notice};
use crate::clipboard::monitor::spawn_clipboard_listener;
use crate::clipboard::{LocalClipboardItem, WindowsClipboard};
use crate::files::{sweep_partials, volume_of, FreeSpace, PARTIAL_MAX_AGE};
use crate::helper::{HelperSystem, LinkState, LinkView};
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

/// How often a connected phone's live figures (RTT, packets) are pushed to the UI: the keepalive
/// pings, and so the Pongs that update the RTT, come every 2 s. The first push comes sooner, so
/// the connect-time figures are soon replaced by real ones.
const TELEMETRY_EVERY: Duration = Duration::from_secs(2);
const TELEMETRY_FIRST: Duration = Duration::from_secs(1);

/// How long the sender of a clipboard image waits for the phone's verdict on it, from the moment
/// the image is queued.
const IMAGE_VERDICT_WAIT: Duration = Duration::from_secs(60);

/// How often the network facts are read again while the window is visible (a network switched to
/// Private, or a firewall rule changed elsewhere, raises no event). Never while hidden or
/// minimized to tray.
const NETWORK_REFRESH_EVERY: u32 = 5;

/// Input that arrived within this long counts as arriving, for starting a block episode: two
/// housekeeping ticks, so input that arrives just after a tick is seen at the next one.
const INPUT_ARRIVING: Duration = Duration::from_secs(2);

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
    /// Look at the window in front, the input desktop and the lock state, to tell why input is
    /// blocked.
    pub watch_input_block: bool,
    /// Where each session's input events go.
    pub input_sink: Box<dyn Fn() -> Box<dyn InputSink> + Send + Sync>,
    /// The program in front, for the Notepad notice only.
    pub front_program: FrontProgram,
    /// Where text and images from the phone are written.
    pub clipboard: Arc<dyn ClipboardWriter>,
    /// Told about every file and image that arrives.
    pub notifier: Arc<dyn Notifier>,
    /// Where the Windows pointer settings come from.
    pub pointer_settings: PointerSettings,
    /// Where the network facts come from.
    pub network: NetworkReader,
    /// Reports changed network interfaces, so the facts are read again.
    pub watch_adapters: Option<AdapterWatch>,
    /// Threads committing received files, per session.
    pub commit_threads: usize,
    /// Extra time every received chunk takes to write (a slow disk, in tests).
    pub write_delay: Duration,
    /// The admin helper; `None` where there is none.
    pub helper: Option<HelperSystem>,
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
            watch_input_block: true,
            input_sink: Box::new(|| Box::new(SendInputSink)),
            front_program,
            clipboard: Arc::new(SystemClipboard(clipboard)),
            notifier,
            pointer_settings: read_pointer_settings,
            network: Arc::new(network::read_system),
            watch_adapters: Some(network::watch_adapters),
            commit_threads: COMMIT_THREADS,
            write_delay: Duration::ZERO,
            helper: HelperSystem::real(),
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
            watch_input_block: false,
            input_sink: Box::new(make_sink),
            front_program: || None,
            clipboard: Arc::new(super::transfers::SanitizeOnly::default()),
            notifier: Arc::new(crate::notify::Silent),
            pointer_settings: super::input::untouched_settings,
            network: Arc::new(network::NetworkFacts::default),
            watch_adapters: None,
            commit_threads: COMMIT_THREADS,
            write_delay: Duration::ZERO,
            helper: None,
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
    mut services: Services,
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
    if let Some(helper) = services.helper.take() {
        state.start_helper(helper);
    }
    state.start_network_watch(Arc::clone(&services.network), services.watch_adapters);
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
        services.watch_input_block,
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

/// Build the LAN discovery beacon for this tick, or `None` when the UDP input socket is not bound
/// or Synk is exiting: a phone that hears its PC dials it.
/// Beacons continue while a session is live so a second paired phone can discover the PC instead
/// of reporting a false network error (TRUTH-7, contract-050 section 7).
pub(super) fn build_beacon(state: &DaemonState) -> Option<DiscoveryBeacon> {
    if state.input.port() == 0 || state.exiting.load(Ordering::Acquire) {
        return None;
    }
    let cfg = super::read_lock(&state.config);
    Some(DiscoveryBeacon {
        device_id: cfg.device.id.clone(),
        device_name: cfg.device.name.clone(),
        control_port: cfg.network.control_port,
    })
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
        if targets.needs_refresh(Instant::now()) {
            let listed = tokio::task::spawn_blocking(move || super::net::broadcast_targets(port))
                .await
                .unwrap_or_default();
            targets.replace(listed, Instant::now());
        }
        // Built last, so nothing is announced once Synk is exiting.
        let Some(beacon) = build_beacon(&state) else {
            continue;
        };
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
    let local_ip = tcp.local_addr().map(|a| a.ip().to_canonical()).ok();
    let (stream, outcome) = match establish(&state, tcp).await {
        Ok(established) => established,
        Err(err) => {
            report_handshake_failure(&state, remote, &err);
            return;
        }
    };
    drop(handshake_slot);
    run_session(state, services, stream, outcome, remote.ip(), local_ip).await;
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
            features: 0,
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
            if state.refusal_due(remote.ip()) {
                info!(%remote, "refused a device that is not paired");
                state.push_activity("error", refusal_summary(remote.ip()));
            } else {
                debug!(%remote, "refused a device that is not paired");
            }
        }
        SynkError::HandshakeRejected => debug!(%remote, "the peer rejected this PC"),
        _ => debug!(%remote, error = %err, "connection ended before the handshake finished"),
    }
}

/// The activity entry for a device refused because it is not paired and pairing mode is off.
pub(super) fn refusal_summary(ip: IpAddr) -> String {
    format!("Refused a device that isn't paired ({})", ip.to_canonical())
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
        self.session.typist.close();
        let still_owed = {
            let mut proc = lock(&self.session.processor);
            proc.release_all();
            proc.has_owed_releases()
        };
        if still_owed {
            self.state
                .input
                .defer_owed(Arc::clone(&self.session.processor));
        }
        self.session.closed.close();
        let was_current = self.state.sessions.unregister(generation);
        if was_current {
            self.state.clear_input_block();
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

/// Turn away a phone whose session was not admitted, before any frame of a session: `HostBusy`
/// first when another phone has the PC, then a clean close, which the phone reads as the refusal
/// of a PC that no longer trusts it when nothing came before it.
async fn refuse(mut stream: MtlsPeerStream, refusal: Refusal, device: String) {
    match refusal {
        Refusal::Busy(peer_name) => {
            let _ = tokio::time::timeout(
                Duration::from_secs(1),
                stream.send(&ControlFrame::HostBusy { peer_name }),
            )
            .await;
            debug!(%device, "refused automatic connect: another phone is connected");
        }
        Refusal::Removed => {
            debug!(%device, "refused session: peer was removed during its handshake");
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(1), stream.shutdown()).await;
}

#[expect(
    clippy::significant_drop_tightening,
    reason = "the admission keeps the registry locked until `install` consumes it, by design"
)]
async fn run_session(
    state: Arc<DaemonState>,
    services: Arc<Services>,
    stream: MtlsPeerStream,
    outcome: HandshakeOutcome,
    ip: IpAddr,
    local_ip: Option<IpAddr>,
) {
    let allow_replace_other =
        outcome.paired_now || (outcome.peer_features & FEATURE_USER_INITIATED) != 0;
    let processor = Arc::new(Mutex::new(HostInputProcessor::new(
        state.input_sink((services.input_sink)()),
    )));
    let paired_now = outcome.paired_now;
    let peer_fp = outcome.peer_fp;
    // From here to `install` nothing waits: the registry stays locked, so no other session can
    // register between the checks and this one, and a refused phone gets no `Ping` first.
    let admission = match state.sessions.admit(&peer_fp, allow_replace_other, || {
        paired_now || super::read_lock(&state.trust_store).contains(&peer_fp)
    }) {
        Ok(admission) => admission,
        Err(refusal) => {
            // On its own task: this one may not wait while it holds an `Admission`'s type.
            tokio::spawn(refuse(stream, refusal, outcome.peer_name));
            return;
        }
    };

    let (reader, writer) = stream.into_split();
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        rtt_us,
        rtt_min_us,
        mut closed,
    } = Session::start(reader, writer);

    let generation = state.input.reserve_generation();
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
        app_version: outcome.peer_app_version,
        ip,
        local_ip,
        peer_fp,
        closed: closed.clone(),
        bulk,
        transfers,
        files_lane,
        files_control,
        rtt_us,
        rtt_min_us,
        typist: Typist::start(
            Arc::clone(&processor),
            Arc::clone(&state.input),
            Arc::new(SystemClock),
        ),
        processor,
        images,
        notices: HostNotifier::new(hi.clone()),
    });
    let turned_away = admission.install(Arc::clone(&session));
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
        // Its teardown may take a moment; what it still had to type must not mix with this one's.
        loser.typist.close();
        if loser.peer_fp == session.peer_fp {
            // The same device came back (a Wi-Fi blip): it should reconnect if this ends too.
            loser.closed.close();
        } else {
            // Another device took over: send HostBusy and close orderly so the old phone reports
            // `Disconnected.code = "replaced"` and does not reconnect and evict this one in turn.
            loser.closed.close_orderly_with(ControlFrame::HostBusy {
                peer_name: session.device_name.clone(),
            });
            took_over_from = Some(loser.device_name.clone());
        }
    }
    if !state.input.publish_for(
        generation,
        ip,
        &outcome.udp_key,
        Arc::clone(&session.processor),
    ) {
        // Only a newer session publishes past this one, and registering it closed this one.
        debug!(device = %session.device_name, "input slot taken by a newer session");
    }
    info!(device = %session.device_name, %ip, "session established");
    let trust_state = Arc::clone(&state);
    let peer_fp = session.peer_fp;
    match tokio::task::spawn_blocking(move || trust_state.note_peer_connected(&peer_fp)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!(error = %err, "could not note when the phone connected"),
        Err(err) => warn!(error = %err, "trust-store task failed"),
    }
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
    if !state.input.enabled() {
        state.set_input_block(Some(&session), blocked::REMOTE_INPUT_OFF);
    }
    let mut router = Router::default();
    let mut notepad_open = state.notepad_open.subscribe();
    if *notepad_open.borrow() {
        notepad_open.mark_changed();
    }

    let mut telemetry = interval_at(
        tokio::time::Instant::now() + TELEMETRY_FIRST,
        TELEMETRY_EVERY,
    );
    telemetry.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            frame = incoming.recv() => match frame {
                Some(frame) => handle_frame(&state, &services, &session, &clip_lane, &mut router, frame).await,
                None => break,
            },
            Ok(()) = notepad_open.changed() => {
                let open = *notepad_open.borrow_and_update();
                let _ = hi.send(ControlFrame::NotepadTip { open }).await;
            }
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

/// Handle one frame from the phone. Keys go to the session's typist; everything else is routed to
/// its lane before any work. A failure is the frame's own problem: it is logged or answered with
/// a `TransferResult`, and the session carries on.
async fn handle_frame(
    state: &Arc<DaemonState>,
    services: &Services,
    session: &ActiveSession,
    clip_lane: &mpsc::Sender<WorkItem>,
    router: &mut Router,
    frame: ControlFrame,
) {
    match frame {
        ControlFrame::KeyEvent(key) => {
            state.input.note_key();
            session.typist.push(&key);
            notepad_notice::consider(state, &key.text, services.front_program);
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
/// is on), read the network facts again now and then while the window is visible, and keep
/// `input_block` current, telling the user once per block episode (the system is looked at only
/// when `watch_input_block` is on).
async fn run_housekeeping(state: Arc<DaemonState>, wlan_streaming: bool, watch_input_block: bool) {
    run_housekeeping_every(
        state,
        wlan_streaming,
        watch_input_block,
        Duration::from_secs(1),
    )
    .await;
}

pub(super) async fn run_housekeeping_every(
    state: Arc<DaemonState>,
    wlan_streaming: bool,
    watch_input_block: bool,
    tick_every: Duration,
) {
    let mut look = watch_input_block.then(SystemLook::default);
    run_housekeeping_with(state, wlan_streaming, tick_every, Instant::now, move || {
        look.as_mut().map_or(SystemView::UNKNOWN, SystemLook::look)
    })
    .await;
}

pub(super) async fn run_housekeeping_with(
    state: Arc<DaemonState>,
    wlan_streaming: bool,
    tick_every: Duration,
    clock: impl Fn() -> Instant,
    mut look: impl FnMut() -> SystemView,
) {
    let mut ticker = interval(tick_every);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut streaming = wlan_streaming.then(wifi::MediaStreaming::default);
    let mut blocks = BlockWatch::default();
    let mut ticks = 0u32;
    loop {
        ticker.tick().await;
        let now = clock();
        ticks = ticks.wrapping_add(1);
        if (ticks.is_multiple_of(NETWORK_REFRESH_EVERY) || state.is_network_stale())
            && should_refresh_network(&state).await
        {
            state.refresh_network();
        }

        state.note_helper_session();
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

        let Some(session) = session else {
            blocks.reset();
            state.set_input_block(None, blocked::FLOWS);
            continue;
        };
        if !state.input.enabled() {
            blocks.reset();
            state.set_input_block(Some(&session), blocked::REMOTE_INPUT_OFF);
            continue;
        }
        let (failures, processor_blocked) = {
            let processor = lock(&session.processor);
            (processor.failures(), processor.is_blocked())
        };
        let arriving = state
            .input
            .since_last_input()
            .is_some_and(|since| since < INPUT_ARRIVING);
        let view = if arriving || blocks.is_active() {
            look()
        } else {
            SystemView::UNKNOWN
        };
        blocks.link = state.helper_link();
        let (value, started) = blocks.decide_at(
            session.generation,
            failures,
            processor_blocked,
            view,
            arriving,
            now,
        );
        if let Some(value) = started {
            report_block(&state, value);
        }
        state.set_input_block(Some(&session), value);
    }
}

/// Only query Tauri's UI thread when the `"main"` window actually exists; run `window_visible`
/// on the blocking pool so the UI loop cannot stall a Tokio worker.
async fn should_refresh_network(state: &Arc<DaemonState>) -> bool {
    if !state.window_open() {
        return false;
    }
    let state = Arc::clone(state);
    tokio::task::spawn_blocking(move || state.window_visible())
        .await
        .unwrap_or(false)
}

/// The one notice of a block episode: a warn line, a Windows notification and an activity entry.
pub(super) fn report_block(state: &DaemonState, value: u8) {
    warn!(input_block = value, "Windows is blocking injected input");
    state.notifier().say(blocked::notification(value));
    state.push_activity("input", blocked::activity(value));
}

/// How long a detector-A-only blocked episode lasts with no further input before ending.
const DETECTOR_A_IDLE_END: Duration = Duration::from_secs(30);

/// The current session's blocked-input state, decided once a second.
#[derive(Default)]
pub(super) struct BlockWatch {
    generation: u64,
    /// Refused `SendInput` batches counted at the last look.
    failures: u64,
    /// When detector A last saw a refused batch that has not yet been followed by an accepted one.
    last_refusal: Option<Instant>,
    /// The view explained that refusal: the PC was locked or a secure desktop (lock screen or UAC
    /// prompt) had the input.
    refusal_explained: bool,
    /// When the PC was last seen locked.
    locked_at: Option<Instant>,
    /// How the link to the admin helper stands at this look.
    pub(super) link: LinkView,
    episode: BlockEpisode,
}

impl BlockWatch {
    /// Decide the `input_block` value for session `generation` from its count of refused batches
    /// (detector A: stays active after a refusal while `processor_blocked` holds, ending when a
    /// batch is accepted, when the lock screen or secure desktop that explained the refusal is
    /// gone, or, unless the PC is locked, after `DETECTOR_A_IDLE_END` with no further refusals),
    /// what the system shows, how `link` stands and whether input is arriving. Also returns the
    /// value when a new episode starts.
    #[cfg(test)]
    pub(super) fn decide(
        &mut self,
        generation: u64,
        failures: u64,
        processor_blocked: bool,
        view: SystemView,
        arriving: bool,
    ) -> (u8, Option<u8>) {
        self.decide_at(
            generation,
            failures,
            processor_blocked,
            view,
            arriving,
            Instant::now(),
        )
    }

    pub(super) fn decide_at(
        &mut self,
        generation: u64,
        failures: u64,
        processor_blocked: bool,
        view: SystemView,
        arriving: bool,
        now: Instant,
    ) -> (u8, Option<u8>) {
        if generation != self.generation {
            *self = Self {
                generation,
                link: self.link,
                ..Self::default()
            };
        }
        let locked = matches!(view.locked, Some(true));
        if locked {
            self.locked_at = Some(now);
        }
        // Input refused since the last look counts as refused before the cause went; if refusals go
        // on, the next look sees them.
        let cause_gone = self.last_refusal.is_some()
            && self.refusal_explained
            && matches!(view.desktop, blocked::InputDesktop::User)
            && !locked;
        if !processor_blocked || cause_gone {
            self.last_refusal = None;
        } else if failures > self.failures {
            self.last_refusal = Some(now);
            self.refusal_explained =
                matches!(view.desktop, blocked::InputDesktop::Secure) || locked;
        } else {
            // A PC that stays locked stays blocked, however long the phone is idle.
            let idle = !locked
                && self
                    .last_refusal
                    .is_some_and(|at| now.saturating_duration_since(at) >= DETECTOR_A_IDLE_END);
            if idle {
                self.last_refusal = None;
            }
        }
        self.failures = failures;
        let refused = self.last_refusal.is_some();
        let blocked = locked
            || match self.link.state {
                LinkState::Up => self.link.refuses(self.locked_at, now),
                // The helper may take the input in a moment: say nothing new until it is known.
                LinkState::Starting => self.is_active(),
                LinkState::Down => true,
            };
        let cause = if blocked {
            block_cause(refused, view)
        } else {
            blocked::FLOWS
        };
        let started = self.episode.update(cause, arriving);
        (self.episode.value(), started)
    }

    const fn is_active(&self) -> bool {
        self.episode.value() != blocked::FLOWS
    }

    const fn reset(&mut self) {
        self.last_refusal = None;
        self.episode.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::helper::Refusals;

    /// AC-17 (PCD-6): alternating refused batches and 2 s pauses stay one episode (one
    /// notification and one activity entry); an accepted batch ends it, and 30 s with no input
    /// also ends it.
    #[test]
    fn pauses_in_typing_keep_one_blocked_episode_until_accepted_or_thirty_seconds_idle() {
        use crate::notify::Notifier;

        #[derive(Default)]
        struct CountingNotifier(Mutex<Vec<String>>);
        impl Notifier for CountingNotifier {
            fn received(&self, _: crate::notify::Received) {}

            fn say(&self, message: &str) {
                lock(&self.0).push(message.to_owned());
            }
        }

        let dir = std::env::temp_dir().join(format!("synk-pcd6-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = DaemonState::with_dirs(dir.join("data"), dir.join("downloads")).unwrap();
        let notifier = Arc::new(CountingNotifier::default());
        state.set_notifier(Arc::clone(&notifier) as Arc<dyn Notifier>);

        let mut watch = BlockWatch::default();
        let none = SystemView::UNKNOWN;
        let t0 = Instant::now();
        let secs = Duration::from_secs;

        // 10 rounds of (refused batch, 2 s pause) within 30 s -> one episode, one notice/activity.
        let mut failures = 0u64;
        for round in 0..10u64 {
            let t_refuse = t0 + secs(round * 3);
            failures += 1;
            let (val, started) = watch.decide_at(1, failures, true, none, true, t_refuse);
            assert_eq!(val, 2, "round {round} refused");
            if let Some(v) = started {
                report_block(&state, v);
            }
            for pause in 1..=2u64 {
                let (val, started) =
                    watch.decide_at(1, failures, true, none, false, t_refuse + secs(pause));
                assert_eq!(
                    (val, started),
                    (2, None),
                    "round {round} pause +{pause}s must stay in same episode"
                );
            }
        }
        assert_eq!(
            lock(&notifier.0).len(),
            1,
            "ten bursts with 2 s pauses must raise exactly one notification"
        );
        assert_eq!(
            state.snapshot().recent_activity.len(),
            1,
            "ten bursts with 2 s pauses must add exactly one activity entry"
        );

        // An accepted batch ends the episode immediately.
        assert_eq!(
            watch.decide_at(1, failures, false, none, true, t0 + secs(31)),
            (0, None),
            "accepted batch ends episode"
        );

        // A later refusal starts a new episode, and 30 s with no input ends it.
        failures += 1;
        let t_second = t0 + secs(35);
        assert_eq!(
            watch.decide_at(1, failures, true, none, true, t_second),
            (2, Some(2))
        );
        assert_eq!(
            watch.decide_at(1, failures, true, none, false, t_second + secs(29)),
            (2, None),
            "still active at 29 s idle"
        );
        assert_eq!(
            watch.decide_at(1, failures, true, none, false, t_second + secs(30)),
            (0, None),
            "30 s with no input ends the episode"
        );
        // After 30 s idle, a subsequent refusal starts a fresh episode.
        failures += 1;
        assert_eq!(
            watch.decide_at(1, failures, true, none, true, t_second + secs(31)),
            (2, Some(2))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P4: detector A alone (refusals on an unknown desktop) stays one episode across short pauses
    /// and clears when a flush is accepted or after 30 s with no input.
    #[test]
    fn refusals_make_one_episode_that_ends_when_accepted_or_idle() {
        let mut watch = BlockWatch::default();
        let none = SystemView::UNKNOWN;
        let t = Instant::now();
        let secs = Duration::from_secs;
        assert_eq!(watch.decide_at(1, 0, false, none, true, t), (0, None));
        assert_eq!(
            watch.decide_at(1, 40, true, none, true, t + secs(1)),
            (2, Some(2))
        );
        assert_eq!(
            watch.decide_at(1, 90, true, none, true, t + secs(2)),
            (2, None),
            "same episode"
        );
        assert_eq!(
            watch.decide_at(1, 90, true, none, false, t + secs(4)),
            (2, None),
            "a short pause stays in the same episode"
        );
        assert_eq!(
            watch.decide_at(1, 95, true, none, true, t + secs(5)),
            (2, None),
            "resumed refusals stay in the same episode"
        );
        assert_eq!(
            watch.decide_at(1, 98, false, none, true, t + secs(6)),
            (0, None),
            "clears in the same tick once a later flush succeeds"
        );
        assert_eq!(
            watch.decide_at(2, 3, true, none, true, t + secs(7)),
            (2, Some(2)),
            "a new session counts from its own zero"
        );
    }

    /// VERIFY B: refusals the lock screen or a UAC prompt explains end with it: once the user's
    /// desktop is back the block clears at the next look, with the phone idle, instead of reading
    /// "a UAC prompt is up" for up to 30 s.
    #[test]
    fn refusals_explained_by_the_lock_screen_or_a_uac_prompt_end_when_it_closes() {
        let unlocked = SystemView {
            outranked: false,
            desktop: blocked::InputDesktop::User,
            locked: Some(false),
        };
        let locked = SystemView {
            desktop: blocked::InputDesktop::Secure,
            locked: Some(true),
            ..unlocked
        };
        let uac = SystemView {
            desktop: blocked::InputDesktop::Secure,
            ..unlocked
        };
        for (cause, view) in [(blocked::LOCKED, locked), (blocked::UAC_PROMPT, uac)] {
            let mut watch = BlockWatch::default();
            assert_eq!(watch.decide(1, 3, true, view, true), (cause, Some(cause)));
            assert_eq!(watch.decide(1, 3, true, view, false), (cause, None));
            assert_eq!(
                watch.decide(1, 3, true, unlocked, false),
                (blocked::FLOWS, None),
                "cause {cause} gone"
            );
        }
        // A refusal on the user's own desktop has no visible cause to wait for: it keeps detector
        // A's 30 s.
        let mut watch = BlockWatch::default();
        assert_eq!(watch.decide(1, 3, true, unlocked, true), (2, Some(2)));
        assert_eq!(watch.decide(1, 3, true, unlocked, false), (2, None));
    }

    /// Input refused in the same second the PC is unlocked or a UAC prompt closes belongs to the
    /// cause that is gone: it does not turn into "a UAC prompt is up". Refusals that go on there are
    /// reported at the next look.
    #[test]
    fn a_refusal_just_before_its_cause_ends_does_not_outlive_it() {
        let unlocked = SystemView {
            outranked: false,
            desktop: blocked::InputDesktop::User,
            locked: Some(false),
        };
        for (cause, locked) in [(blocked::LOCKED, true), (blocked::UAC_PROMPT, false)] {
            let refusing = SystemView {
                desktop: blocked::InputDesktop::Secure,
                locked: Some(locked),
                ..unlocked
            };
            let mut watch = BlockWatch::default();
            assert_eq!(
                watch.decide(1, 3, true, refusing, true),
                (cause, Some(cause))
            );
            assert_eq!(
                watch.decide(1, 4, true, unlocked, true),
                (blocked::FLOWS, None),
                "cause {cause} gone"
            );
            assert_eq!(
                watch.decide(1, 4, true, unlocked, false),
                (blocked::FLOWS, None)
            );
            assert_eq!(watch.decide(1, 5, true, unlocked, true), (2, Some(2)));
        }
    }

    /// A locked PC blocks only what Windows refuses: nothing is said while the pointer still moves
    /// on the lock screen, and from the first refusal the block lasts until the PC is unlocked,
    /// however long the phone is idle, or takes input again.
    #[test]
    fn a_locked_pc_is_reported_only_once_windows_refuses_input() {
        let secs = Duration::from_secs;
        let t = Instant::now();
        for desktop in [blocked::InputDesktop::User, blocked::InputDesktop::Secure] {
            let locked = SystemView {
                outranked: false,
                desktop,
                locked: Some(true),
            };
            let unlocked = SystemView {
                desktop: blocked::InputDesktop::User,
                locked: Some(false),
                ..locked
            };
            let mut watch = BlockWatch::default();
            assert_eq!(watch.decide_at(1, 0, false, locked, true, t), (0, None));
            assert_eq!(
                watch.decide_at(1, 2, true, locked, true, t + secs(1)),
                (3, Some(3))
            );
            assert_eq!(
                watch.decide_at(1, 2, true, locked, false, t + secs(600)),
                (3, None),
                "idle while still locked"
            );
            assert_eq!(
                watch.decide_at(1, 2, true, unlocked, false, t + secs(601)),
                (0, None)
            );
            assert_eq!(
                watch.decide_at(1, 4, true, locked, true, t + secs(700)),
                (3, Some(3))
            );
            assert_eq!(
                watch.decide_at(1, 4, false, locked, true, t + secs(701)),
                (0, None),
                "input goes through again"
            );
        }
    }

    /// P4: an administrator window in front starts an episode only once input arrives, and it
    /// ends when the window leaves even with no input arriving.
    #[test]
    fn a_window_above_synk_blocks_while_it_is_in_front() {
        let mut watch = BlockWatch::default();
        let admin = SystemView {
            outranked: true,
            desktop: blocked::InputDesktop::User,
            locked: Some(false),
        };
        let clear = SystemView {
            outranked: false,
            ..admin
        };
        assert_eq!(watch.decide(1, 0, false, admin, false), (0, None));
        assert_eq!(watch.decide(1, 0, false, admin, true), (1, Some(1)));
        assert_eq!(watch.decide(1, 0, false, admin, false), (1, None));
        assert_eq!(watch.decide(1, 0, false, clear, false), (0, None));
    }

    /// The view with an administrator window in front.
    const ADMIN: SystemView = SystemView {
        outranked: true,
        desktop: blocked::InputDesktop::User,
        locked: Some(false),
    };
    /// The view with a UAC prompt up.
    const UAC: SystemView = SystemView {
        outranked: false,
        desktop: blocked::InputDesktop::Secure,
        locked: Some(false),
    };

    /// A look with the helper's link up whose injector refused from `first` to `last`.
    fn up(run: Option<(Instant, Instant)>) -> LinkView {
        LinkView {
            state: LinkState::Up,
            refusals: run.map(|(first, last)| Refusals { first, last }),
        }
    }

    const STARTING: LinkView = LinkView {
        state: LinkState::Starting,
        refusals: None,
    };

    /// A8: every combination of link state, how long the injector has refused, whether `SendInput`
    /// took the input, the window in front, the input desktop and the lock state, for a fresh
    /// episode with input arriving.
    #[test]
    fn a_fresh_block_depends_on_the_link_and_what_the_injector_refuses() {
        use blocked::InputDesktop::{Secure, Unknown, User};
        let now = Instant::now() + Duration::from_secs(100);
        let ago = |ms| now.checked_sub(Duration::from_millis(ms)).unwrap();
        // (link, whether an injector that behaves like this keeps input out)
        let links = [
            (LinkView::default(), None),
            (STARTING, None),
            (up(None), Some(false)),
            (up(Some((ago(1_999), ago(0)))), Some(false)),
            (up(Some((ago(2_000), ago(0)))), Some(true)),
            (up(Some((ago(31_999), ago(29_999)))), Some(true)),
            (up(Some((ago(40_000), ago(30_000)))), Some(false)),
        ];
        let mut rows = 0;
        for (link, keeps_out) in links {
            for refused in [false, true] {
                for outranked in [false, true] {
                    for desktop in [User, Secure, Unknown] {
                        for locked in [Some(false), Some(true), None] {
                            let view = SystemView {
                                outranked,
                                desktop,
                                locked,
                            };
                            let without_helper = if locked == Some(true) {
                                if refused {
                                    3
                                } else {
                                    0
                                }
                            } else if desktop == Secure {
                                2
                            } else if outranked {
                                1
                            } else if refused {
                                2
                            } else {
                                0
                            };
                            let silent = locked != Some(true)
                                && (link.state == LinkState::Starting || keeps_out == Some(false));
                            let want = if silent { 0 } else { without_helper };
                            let mut watch = BlockWatch {
                                link,
                                ..BlockWatch::default()
                            };
                            assert_eq!(
                                watch.decide_at(1, u64::from(refused), refused, view, true, now),
                                (want, (want != 0).then_some(want)),
                                "{link:?} {refused} {view:?}"
                            );
                            rows += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(rows, 7 * 2 * 2 * 3 * 3);
    }

    /// A8: a UAC prompt that takes 1.5 s to open, and one last batch refused while it opens with
    /// the phone idle afterwards, raise nothing; an injector that goes on refusing for 2 s does,
    /// also when `SendInput` reports success over an administrator window. The input refused while
    /// the PC was locked does not count once it is unlocked.
    #[test]
    fn with_the_link_up_only_an_injector_that_goes_on_refusing_is_a_block() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let mut watch = BlockWatch {
            link: up(Some((at(0), at(900)))),
            ..BlockWatch::default()
        };
        assert_eq!(watch.decide_at(1, 9, true, UAC, true, at(1_000)), (0, None));
        watch.link = up(None);
        assert_eq!(
            watch.decide_at(1, 15, false, UAC, true, at(2_000)),
            (0, None)
        );

        watch.link = up(Some((at(3_000), at(3_000))));
        for second in 4..40 {
            let look = watch.decide_at(1, 16, true, UAC, second < 6, at(second * 1_000));
            assert_eq!(look, (0, None), "{second} s");
        }

        watch.link = up(Some((at(50_000), at(51_900))));
        assert_eq!(
            watch.decide_at(1, 30, true, UAC, true, at(52_000)),
            (0, None)
        );
        watch.link = up(Some((at(50_000), at(52_900))));
        assert_eq!(
            watch.decide_at(1, 40, true, UAC, true, at(53_000)),
            (2, Some(2))
        );
        watch.link = up(None);
        assert_eq!(
            watch.decide_at(1, 40, false, UAC, true, at(54_000)),
            (0, None)
        );

        watch.link = up(Some((at(60_000), at(62_100))));
        assert_eq!(
            watch.decide_at(1, 40, false, ADMIN, true, at(63_000)),
            (1, Some(1)),
            "SendInput reports success, but the window never gets the input"
        );

        let locked = SystemView {
            locked: Some(true),
            ..UAC
        };
        let mut watch = BlockWatch {
            link: up(Some((at(70_000), at(74_900)))),
            ..BlockWatch::default()
        };
        assert_eq!(
            watch.decide_at(1, 50, true, locked, true, at(75_000)),
            (3, Some(3))
        );
        watch.link = up(Some((at(70_000), at(75_500))));
        assert_eq!(
            watch.decide_at(1, 55, true, ADMIN, true, at(76_000)),
            (0, None),
            "those refusals were the lock"
        );
    }

    /// A8: connecting with an administrator window in front says nothing if the link comes up, and
    /// says it once if it does not. A link lost while a prompt is up brings the normal notice, and
    /// a link that comes up ends a running episode.
    #[test]
    fn a_link_that_starts_holds_a_notice_back_and_a_lost_one_brings_it() {
        let t = Instant::now();
        let at = |secs| t + Duration::from_secs(secs);
        let mut watch = BlockWatch {
            link: STARTING,
            ..BlockWatch::default()
        };
        assert_eq!(watch.decide_at(1, 0, false, ADMIN, true, at(0)), (0, None));
        watch.link = up(None);
        assert_eq!(watch.decide_at(1, 0, false, ADMIN, true, at(1)), (0, None));
        watch.link = LinkView::default();
        assert_eq!(watch.decide_at(1, 2, true, UAC, true, at(2)), (2, Some(2)));
        watch.link = STARTING;
        assert_eq!(watch.decide_at(1, 4, true, UAC, true, at(3)), (2, None));
        watch.link = up(None);
        assert_eq!(watch.decide_at(1, 4, true, UAC, true, at(4)), (0, None));

        let mut watch = BlockWatch {
            link: STARTING,
            ..BlockWatch::default()
        };
        assert_eq!(watch.decide_at(2, 0, false, ADMIN, true, at(4)), (0, None));
        watch.link = LinkView::default();
        assert_eq!(
            watch.decide_at(2, 0, false, ADMIN, true, at(5)),
            (1, Some(1))
        );
        assert_eq!(watch.decide_at(2, 0, false, ADMIN, true, at(6)), (1, None));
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
