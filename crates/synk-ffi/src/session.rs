//! One connection attempt as a single task: connect, handshake, then run the session until it
//! ends. Everything the attempt owns (pairing prompt, transfer sender, receiver thread) is
//! dropped with the task, so aborting it from `Engine::connect`/`disconnect` cleans up by itself.

use std::collections::HashSet;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use synk_core::crypto::random_bytes;
use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::{AskAction, ControlFrame, FEATURE_USER_INITIATED, PROTOCOL_VERSION};
use synk_core::sanitize::sanitize_clipboard_text;
use synk_core::session::{
    handshake, HandshakeOutcome, LocalInfo, PairingPrompt, Role, Session, SessionClosed,
    SessionEnd, SessionHandles,
};
use synk_core::transfer::{
    for_receiver, for_sender, FileSource, OutgoingFile, TransferEvent, TransferSender,
    TransferState, MAX_OFFERS_AHEAD,
};
use synk_core::transport::{connect_mtls, FrameReader, FrameWriter, UdpInputSender};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::{debug, warn};

use crate::engine::{Link, OutJob, Pending, PointerLink, Shared, JOB_QUEUE};
use crate::events::Event;
use crate::incoming::{self, ReceiverInputs};
use crate::lock;

/// How often the session's round-trip time is reported to the UI.
const LATENCY_EVERY: Duration = Duration::from_secs(2);

/// Clipboard images handed to the sender and not finished yet. Jobs beyond this wait in the job
/// queue (with their descriptors). The transfer list's files open theirs only while streaming and
/// go to the sender directly.
const IN_SENDER: usize = 2 * MAX_OFFERS_AHEAD;

/// The jobs the pump handed to the sender and that have not finished.
type Sent = HashSet<u64>;

struct Established {
    outcome: HandshakeOutcome,
    udp: UdpInputSender,
    reader: FrameReader,
    writer: FrameWriter,
    host_ip: IpAddr,
    first_frame: Option<ControlFrame>,
    /// The id this phone has the PC pinned under.
    host_id: String,
}

enum EstablishOutcome {
    Ready(Box<Established>),
    Busy {
        host_name: String,
        peer_name: String,
    },
}

enum PumpEnd {
    Ended(Arc<SessionEnd>),
    Replaced(String),
}

/// What the user reads when the PC runs an older or a newer protocol than this phone.
pub(crate) const OLDER_PC: &str = "this PC runs an older version of Synk; update Synk on the PC";
pub(crate) const NEWER_PC: &str = "this PC runs a newer version of Synk; update Synk on this phone";

/// `Error.message` of `pairing_closed`: a pairing attempt refused in TLS.
const PAIRING_CLOSED: &str =
    "Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone.";

/// `Error.message` of `handshake_rejected`: a PC this phone was paired with refused it.
const NO_LONGER_TRUSTED: &str = "This PC no longer trusts this phone. Pair again.";

/// Map an error to the `Error.code` Kotlin understands and a message for the user.
pub(crate) fn classify(err: &SynkError) -> (&'static str, String) {
    let code = match err {
        SynkError::HandshakeRejected => {
            return ("handshake_rejected", NO_LONGER_TRUSTED.to_owned())
        }
        SynkError::PairingClosed => return ("pairing_closed", PAIRING_CLOSED.to_owned()),
        SynkError::ProtocolVersion(peer) => {
            let message = if *peer < PROTOCOL_VERSION {
                OLDER_PC
            } else {
                NEWER_PC
            };
            return ("protocol", message.to_owned());
        }
        SynkError::PeerMismatch => {
            return (
                "peer_mismatch",
                "this PC's identity changed, or it is not the PC you paired with".to_owned(),
            )
        }
        SynkError::PairingFailed(reason) => return ("pairing_failed", (*reason).to_owned()),
        SynkError::PairingRejected => "pairing_failed",
        SynkError::Protocol(_) => "protocol",
        SynkError::UntrustedPeer(_) => "pairing_required",
        SynkError::Timeout(_)
        | SynkError::PeerClosed
        | SynkError::Transport(_)
        | SynkError::Io(_)
        | SynkError::Config(_)
        | SynkError::Crypto(_)
        | SynkError::Sanitize(_)
        | SynkError::Refused(_) => "io",
    };
    (code, err.to_string())
}

fn end_reason(end: &SessionEnd) -> (&'static str, String) {
    match end {
        SessionEnd::Closed => ("error", "the connection was closed".to_owned()),
        SessionEnd::PeerEnded => ("host_closed", "the PC ended the connection".to_owned()),
        SessionEnd::Timeout => ("timeout", "the PC stopped responding".to_owned()),
        SessionEnd::Error(err) => ("error", classify(err).1),
    }
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    generation: u64,
    addr: SocketAddr,
    pairing_mode: bool,
    user_initiated: bool,
) {
    match establish(&shared, generation, addr, pairing_mode, user_initiated).await {
        Ok(EstablishOutcome::Ready(established)) => drive(&shared, generation, *established).await,
        Ok(EstablishOutcome::Busy {
            host_name,
            peer_name,
        }) => {
            shared.host_busy(generation, &host_name, &peer_name);
        }
        Err(err) => {
            warn!(error = %err, pairing_mode, "connection attempt failed");
            shared.attempt_failed(generation, &err);
        }
    }
}

/// Refused in TLS while pairing a PC this phone holds no pin for: the PC is not in pairing mode
/// (one that forgot this phone refuses the same way, but this phone never paired with it).
fn classify_pairing_refusal(err: SynkError, pairing_mode: bool, trusts_host: bool) -> SynkError {
    if pairing_mode && !trusts_host && matches!(err, SynkError::HandshakeRejected) {
        SynkError::PairingClosed
    } else {
        err
    }
}

async fn establish(
    shared: &Arc<Shared>,
    generation: u64,
    addr: SocketAddr,
    pairing_mode: bool,
    user_initiated: bool,
) -> SynkResult<EstablishOutcome> {
    let mut stream = connect_mtls(addr, shared.client_config(pairing_mode)?)
        .await
        .map_err(|err| classify_pairing_refusal(err, pairing_mode, false))?;

    // Trust is decided from the certificate the TLS session actually presented.
    let trusts_host = lock(&shared.trust).contains(&stream.peer_fingerprint());
    let local = LocalInfo {
        device_id: shared.device_id.clone(),
        device_name: shared.device_name.clone(),
        udp_port: 0,
        features: if user_initiated {
            FEATURE_USER_INITIATED
        } else {
            0
        },
    };
    let prompt = Prompt {
        generation,
        shared: Arc::clone(shared),
        pairing_mode,
    };
    let outcome = handshake(
        &mut stream,
        Role::Phone,
        &local,
        trusts_host,
        shared.identity.fingerprint_sha256,
        &prompt,
    )
    .await
    .map_err(|err| classify_pairing_refusal(err, pairing_mode, trusts_host))?;

    let host_id = remember_host(shared, &outcome, addr).await?;

    let (mut reader, mut writer) = stream.into_split();
    // The PC may turn the attempt away right after the handshake: an automatic one with
    // `HostBusy`, and any one with a clean close when it removed this phone meanwhile. Waiting for
    // its first post-handshake frame (either of those or the immediate keepalive `Ping`) keeps us
    // from emitting a bogus `Connected` event.
    let first_frame = match tokio::time::timeout(Duration::from_secs(5), reader.recv()).await {
        Ok(Ok(ControlFrame::HostBusy { peer_name })) => {
            let _ = tokio::time::timeout(Duration::from_secs(1), writer.shutdown()).await;
            return Ok(EstablishOutcome::Busy {
                host_name: outcome.peer_name,
                peer_name,
            });
        }
        Ok(Ok(ControlFrame::Ping { timestamp_us })) => {
            let _ = writer.send(&ControlFrame::Pong { timestamp_us }).await;
            None
        }
        Ok(Ok(other)) => Some(other),
        // The refusal a PC that no longer trusts this phone gives in TLS, given after it instead.
        Ok(Err(SynkError::PeerClosed)) if reader.ended_cleanly() => {
            return Err(SynkError::HandshakeRejected)
        }
        Ok(Err(err)) => return Err(err),
        Err(_) => return Err(SynkError::Timeout("host response")),
    };

    let udp = UdpInputSender::connect(
        SocketAddr::new(addr.ip(), outcome.peer_udp_port),
        &outcome.udp_key,
    )?;
    Ok(EstablishOutcome::Ready(Box::new(Established {
        outcome,
        udp,
        reader,
        writer,
        host_ip: addr.ip(),
        first_frame,
        host_id,
    })))
}

/// Pin the host if it was just paired, otherwise refresh where it was last reached. Returns the id
/// its pin has, which stays the one from pairing when the PC announces another (its own announced
/// id when no pin is left). The trust store writes its file, so this runs on a blocking thread
/// rather than on the engine's only worker.
async fn remember_host(
    shared: &Arc<Shared>,
    outcome: &HandshakeOutcome,
    addr: SocketAddr,
) -> SynkResult<String> {
    let shared = Arc::clone(shared);
    let (peer_id, peer_name, peer_fp) = (
        outcome.peer_id.clone(),
        outcome.peer_name.clone(),
        outcome.peer_fp,
    );
    let paired_now = outcome.paired_now;
    tokio::task::spawn_blocking(move || {
        let ip = addr.ip().to_string();
        let mut trust = lock(&shared.trust);
        if paired_now {
            trust.pin(&peer_id, &peer_name, &peer_fp, &ip, addr.port())?;
        } else if let Err(err) = trust.update_endpoint(&peer_fp, &ip, addr.port()) {
            warn!(error = %err, "could not remember the host's address");
        }
        Ok(trust.id_of(&peer_fp).map_or(peer_id, str::to_owned))
    })
    .await
    .map_err(|err| SynkError::Transport(format!("trust store task failed: {err}")))?
}

async fn drive(shared: &Arc<Shared>, generation: u64, established: Established) {
    let Established {
        outcome,
        udp,
        reader,
        writer,
        host_ip,
        first_frame,
        host_id,
    } = established;
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        rtt_us,
        rtt_min_us,
        mut closed,
    } = Session::start(reader, writer);

    let receiver = match incoming::spawn_receiver(Arc::clone(shared), hi.clone()) {
        Ok(receiver) => receiver,
        Err(err) => {
            closed.close();
            shared.attempt_failed(generation, &SynkError::Io(err));
            return;
        }
    };
    let (jobs_tx, mut jobs) = mpsc::channel(JOB_QUEUE);
    let (event_tx, mut sender_events) = mpsc::unbounded_channel();
    let sender = TransferSender::start(
        bulk,
        Arc::new(move |event| {
            let _ = event_tx.send(event);
        }),
    );
    let link = Arc::new(Link {
        peer_fp: outcome.peer_fp,
        host_id,
        host_name: outcome.peer_name,
        host_ip: host_ip.to_string(),
        pointer: Arc::new(PointerLink::new(udp, Arc::clone(&shared.telemetry))),
        hi,
        jobs: jobs_tx,
        sender,
        receiver: receiver.clone(),
        closed: closed.clone(),
        rtt_us,
        rtt_min_us,
        host_app_version: outcome.peer_app_version,
        pending: Pending::new(),
    });
    if !shared.install_link(generation, Arc::clone(&link)) {
        closed.close();
        return;
    }

    match pump(
        shared,
        &link,
        first_frame,
        &mut sender_events,
        &mut incoming,
        &mut jobs,
        &receiver,
        &mut closed,
    )
    .await
    {
        PumpEnd::Ended(end) => {
            let (code, reason) = end_reason(&end);
            shared.end_session(generation, code, &reason);
        }
        PumpEnd::Replaced(peer_name) => {
            let reason = if peer_name.is_empty() {
                format!("another device connected to {}", link.host_name)
            } else {
                format!("{peer_name} connected to {}", link.host_name)
            };
            shared.end_session(generation, "replaced", &reason);
        }
    }
}

/// Serve the session until it ends: incoming frames, outbound jobs (handed to the sender while
/// fewer than `IN_SENDER` are unfinished), the sender's reports, and the periodic latency report.
#[expect(
    clippy::too_many_arguments,
    reason = "each channel belongs to one side of the live session"
)]
async fn pump(
    shared: &Arc<Shared>,
    link: &Arc<Link>,
    first_frame: Option<ControlFrame>,
    sender_events: &mut mpsc::UnboundedReceiver<TransferEvent>,
    incoming: &mut mpsc::Receiver<ControlFrame>,
    jobs: &mut mpsc::Receiver<OutJob>,
    receiver: &ReceiverInputs,
    closed: &mut SessionClosed,
) -> PumpEnd {
    let sender = &link.sender;
    let mut latency = interval_at(Instant::now() + LATENCY_EVERY, LATENCY_EVERY);
    latency.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sent = Sent::new();
    let mut notice = HostNotice::default();
    if let Some(frame) = first_frame {
        match frame {
            ControlFrame::HostNotice {
                input_block,
                helper_on,
            } => {
                if let Some(event) = notice.update(input_block, helper_on) {
                    shared.events.push(event);
                }
            }
            ControlFrame::HostBusy { peer_name } => {
                closed.close();
                return PumpEnd::Replaced(peer_name);
            }
            other => on_frame(shared, sender, receiver, other).await,
        }
    }
    loop {
        tokio::select! {
            biased;
            frame = incoming.recv() => match frame {
                Some(ControlFrame::HostNotice { input_block, helper_on }) => {
                    if let Some(event) = notice.update(input_block, helper_on) {
                        shared.events.push(event);
                    }
                }
                Some(ControlFrame::HostBusy { peer_name }) => {
                    closed.close();
                    return PumpEnd::Replaced(peer_name);
                }
                Some(frame) => on_frame(shared, sender, receiver, frame).await,
                None => return PumpEnd::Ended(closed.wait().await),
            },
            end = closed.wait() => {
                while let Ok(frame) = incoming.try_recv() {
                    if let ControlFrame::HostBusy { peer_name } = frame {
                        return PumpEnd::Replaced(peer_name);
                    }
                }
                return PumpEnd::Ended(end);
            }
            Some(job) = jobs.recv(), if sent.len() < IN_SENDER => start_job(shared, link, sender, &mut sent, job),
            Some(event) = sender_events.recv() => on_sender_event(shared, link, &mut sent, event),
            _ = latency.tick() => {
                let rtt_us = link.rtt_us.load(Ordering::Relaxed);
                if rtt_us != 0 {
                    shared.events.push(Event::LatencySample { rtt_us });
                }
            }
        }
    }
}

/// What the PC last said about its input, as Kotlin was told. A session starts at "input reaches
/// Windows, helper off", which is also what `Disconnected` means.
#[derive(Default)]
struct HostNotice {
    input_block: u8,
    helper_on: bool,
}

impl HostNotice {
    /// The event for a `HostNotice` frame, or `None` when it says nothing new. Known values are
    /// 0 (flows), 1 (admin window), 2 (UAC prompt), 3 (PC locked), and 4 (remote input off); any
    /// unknown value counts as 2 (a UAC prompt).
    fn update(&mut self, input_block: u8, helper_on: bool) -> Option<Event> {
        let input_block = if input_block > 4 { 2 } else { input_block };
        if (self.input_block, self.helper_on) == (input_block, helper_on) {
            return None;
        }
        self.input_block = input_block;
        self.helper_on = helper_on;
        Some(Event::HostNotice {
            input_block,
            helper_on,
        })
    }
}

async fn on_frame(
    shared: &Arc<Shared>,
    sender: &TransferSender,
    receiver: &ReceiverInputs,
    frame: ControlFrame,
) {
    match frame {
        ControlFrame::ClipboardText(clip) => {
            if shared.receive_enabled.load(Ordering::Relaxed) {
                match sanitize_clipboard_text(&clip.text) {
                    Ok(_) => shared.events.push(Event::IncomingClipboardText {
                        text: clip.text,
                        sensitive: clip.sensitive,
                    }),
                    Err(err) => debug!(error = %err, "ignored invalid clipboard text"),
                }
            }
        }
        ControlFrame::NotepadTip { open } => shared.events.push(Event::NotepadTip { open }),
        // Answers to what the phone sends go to its sender, the PC's transfers to the receiver
        // thread; a stop may be either. Both keep every frame, in the order it came; the PC keeps
        // its file data within a credit window, so the receiver's queue has room for it.
        frame if for_receiver(&frame) => {
            if for_sender(&frame) {
                sender.handle(frame.clone());
            }
            let _ = receiver.frames.send(frame).await;
        }
        frame if for_sender(&frame) => sender.handle(frame),
        other => debug!(frame = other.kind_name(), "ignored an unexpected frame"),
    }
}

fn start_job(
    shared: &Arc<Shared>,
    link: &Link,
    sender: &TransferSender,
    sent: &mut Sent,
    job: OutJob,
) {
    let OutJob {
        id,
        kind,
        name,
        file,
        total,
    } = job;
    let source = FileSource::with_size(file, total);
    let item = OutgoingFile::file(id, kind, random_bytes(), name, Arc::new(source));
    if sender.send(item) {
        sent.insert(id);
    } else {
        let disconnected = TransferState::Failed("disconnected".into());
        link.finish_transfer(&shared.events, id, &disconnected, false);
    }
}

/// Turn the sender's reports into events for Kotlin: progress while a file streams, the moment it
/// starts, and how it ended.
fn on_sender_event(shared: &Arc<Shared>, link: &Link, sent: &mut Sent, event: TransferEvent) {
    match event {
        TransferEvent::Progress {
            transfer_id,
            done,
            total,
            bytes_per_sec,
        } => {
            if let Some(name) = link.pending.name(transfer_id) {
                shared.events.push(Event::TransferProgress {
                    transfer_id,
                    incoming: false,
                    file_name: name,
                    done,
                    total,
                    bytes_per_sec,
                });
            }
        }
        TransferEvent::State {
            transfer_id,
            state,
            by_peer,
        } => {
            if state.is_final() {
                sent.remove(&transfer_id);
                link.finish_transfer(&shared.events, transfer_id, &state, by_peer);
            } else if let Some(name) = link.pending.name(transfer_id) {
                shared.events.push(Event::TransferStatus {
                    transfer_id,
                    incoming: false,
                    file_name: name,
                    state: "active",
                    reason: String::new(),
                    by_peer,
                    uri: String::new(),
                });
            }
        }
        TransferEvent::Asked {
            key,
            whole_group,
            action,
        } => shared.events.push(Event::TransferAsked {
            key: incoming::hex(&key),
            whole_group,
            action: match action {
                AskAction::Resume => "resume",
                AskAction::Retry => "retry",
                AskAction::Cancel => "cancel",
                AskAction::Unavailable => return,
            },
        }),
        TransferEvent::Incoming { .. } | TransferEvent::Unavailable { .. } => {}
    }
}

/// Shows the code through an event and waits for `respondPairing`.
struct Prompt {
    generation: u64,
    shared: Arc<Shared>,
    pairing_mode: bool,
}

impl PairingPrompt for Prompt {
    /// Only the user starts a pairing: a PC that does not know this phone refuses any other attempt.
    fn may_pair(&self) -> bool {
        self.pairing_mode
    }

    fn confirm(
        &self,
        peer_name: &str,
        code: &str,
        fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let id = self.generation;
        let (answer, decision) = oneshot::channel();
        if !self.shared.register_prompt(id, answer) {
            return Box::pin(async { false });
        }
        self.shared.events.push(Event::PairingPrompt {
            generation: id,
            host_name: peer_name.to_owned(),
            sas_code: code.to_owned(),
            fingerprint_short: fingerprint_short.to_owned(),
        });
        let resolved = PromptResolved {
            shared: Arc::clone(&self.shared),
            id,
        };
        Box::pin(async move {
            let _resolved = resolved;
            decision.await.unwrap_or(false)
        })
    }
}

/// Closes the UI prompt however the wait ends: answered, timed out, or dropped with the attempt.
struct PromptResolved {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for PromptResolved {
    fn drop(&mut self) {
        let mut slot = lock(&self.shared.pairing);
        if matches!(slot.as_ref(), Some((open, _)) if *open != self.id) {
            // A newer prompt already replaced this one and owns the dialog.
            return;
        }
        *slot = None;
        self.shared.events.push(Event::PairingResolved);
        drop(slot);
    }
}

#[cfg(test)]
mod tests {
    use synk_core::session::CODE_TIMED_OUT;

    use super::*;

    #[test]
    fn host_notices_become_events_once_per_change_and_unknown_blocks_read_as_2() {
        let mut notice = HostNotice::default();
        let event = |input_block, helper_on| {
            Some(Event::HostNotice {
                input_block,
                helper_on,
            })
        };
        assert_eq!(notice.update(0, false), None, "the session starts there");
        assert_eq!(notice.update(1, false), event(1, false));
        assert_eq!(notice.update(1, false), None);
        assert_eq!(notice.update(9, false), event(2, false));
        assert_eq!(notice.update(2, false), None, "9 already read as 2");
        assert_eq!(notice.update(255, true), event(2, true));
        assert_eq!(notice.update(3, true), event(3, true));
        assert_eq!(notice.update(4, false), event(4, false));
        assert_eq!(notice.update(4, false), None);
        assert_eq!(notice.update(5, false), event(2, false));
        assert_eq!(notice.update(0, false), event(0, false));
    }

    #[test]
    fn version_errors_tell_which_device_to_update() {
        assert_eq!(
            classify(&SynkError::ProtocolVersion(PROTOCOL_VERSION - 1)),
            ("protocol", OLDER_PC.to_owned())
        );
        assert_eq!(
            classify(&SynkError::ProtocolVersion(PROTOCOL_VERSION + 1)),
            ("protocol", NEWER_PC.to_owned())
        );
    }

    #[test]
    fn every_error_variant_maps_to_its_contract_code() {
        let code = |err: SynkError| classify(&err).0;
        assert_eq!(code(SynkError::HandshakeRejected), "handshake_rejected");
        assert_eq!(code(SynkError::PairingClosed), "pairing_closed");
        assert_eq!(code(SynkError::PeerMismatch), "peer_mismatch");
        assert_eq!(code(SynkError::PairingRejected), "pairing_failed");
        assert_eq!(
            classify(&SynkError::PairingFailed(CODE_TIMED_OUT)),
            (
                "pairing_failed",
                "the code timed out; pair again".to_owned()
            )
        );
        assert_eq!(code(SynkError::Protocol("x".into())), "protocol");
        assert_eq!(code(SynkError::ProtocolVersion(1)), "protocol");
        assert_eq!(
            code(SynkError::UntrustedPeer("x".into())),
            "pairing_required"
        );
        assert_eq!(code(SynkError::Timeout("TCP connect")), "io");
        assert_eq!(code(SynkError::PeerClosed), "io");
        assert_eq!(code(SynkError::Transport("x".into())), "io");
        assert_eq!(code(SynkError::Io(std::io::Error::other("x"))), "io");
    }

    #[test]
    fn a_fingerprint_mismatch_is_never_mistaken_for_a_timeout_by_its_text() {
        // Classification is by variant: the same words in a different variant do not matter.
        let (code, _) = classify(&SynkError::Transport("handshake timed out".into()));
        assert_eq!(code, "io");
        let (code, _) = classify(&SynkError::HandshakeRejected);
        assert_eq!(code, "handshake_rejected");
        let (code, message) = classify(&SynkError::PeerMismatch);
        assert_eq!(code, "peer_mismatch");
        assert!(message.contains("not the PC you paired with"), "{message}");
    }

    #[test]
    fn session_ends_map_to_disconnect_codes() {
        assert_eq!(end_reason(&SessionEnd::Timeout).0, "timeout");
        assert_eq!(
            end_reason(&SessionEnd::Error(SynkError::PeerClosed)).0,
            "error"
        );
        assert_eq!(end_reason(&SessionEnd::Closed).0, "error");
        let (code, reason) = end_reason(&SessionEnd::PeerEnded);
        assert_eq!(
            (code, reason.as_str()),
            ("host_closed", "the PC ended the connection")
        );
    }
}
