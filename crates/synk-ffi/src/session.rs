//! One connection attempt as a single task: connect, handshake, then run the session until it
//! ends. Everything the attempt owns (pairing prompt, outbound transfer, receiver thread) is
//! dropped with the task, so aborting it from `Engine::connect`/`disconnect` cleans up by itself.

use std::future::{pending, Future};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use synk_core::error::{SynkError, SynkResult};
use synk_core::protocol::ControlFrame;
use synk_core::sanitize::sanitize_clipboard_text;
use synk_core::session::transfer::send_transfer;
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, LocalInfo, PairingPrompt, Role, Session, SessionClosed,
    SessionEnd, SessionHandles,
};
use synk_core::transport::{connect_mtls, FrameReader, FrameWriter, UdpInputSender};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval_at, Instant, MissedTickBehavior};
use tracing::{debug, warn};

use crate::engine::{Link, OutJob, Pending, PointerLink, Shared, JOB_QUEUE};
use crate::events::Event;
use crate::{incoming, lock};

/// How often the session's round-trip time is reported to the UI.
const LATENCY_EVERY: Duration = Duration::from_secs(2);

/// The outbound transfer being streamed: its id and the sending future.
type Sending<'a> = (
    u64,
    Pin<Box<dyn Future<Output = SynkResult<()>> + Send + 'a>>,
);

struct Established {
    outcome: HandshakeOutcome,
    udp: UdpInputSender,
    reader: FrameReader,
    writer: FrameWriter,
    host_ip: IpAddr,
}

/// Map an error to the `Error.code` Kotlin understands and a message for the user.
pub(crate) fn classify(err: &SynkError) -> (&'static str, String) {
    let code = match err {
        SynkError::HandshakeRejected => "handshake_rejected",
        SynkError::PeerMismatch => {
            return (
                "peer_mismatch",
                "this PC's identity changed, or it is not the PC you paired with".to_owned(),
            )
        }
        SynkError::PairingRejected | SynkError::PairingFailed(_) => "pairing_failed",
        SynkError::ProtocolVersion(_) => {
            return (
                "protocol",
                "the other device runs an incompatible Synk version".to_owned(),
            )
        }
        SynkError::Protocol(_) => "protocol",
        SynkError::UntrustedPeer(_) => "pairing_required",
        SynkError::Timeout(_)
        | SynkError::PeerClosed
        | SynkError::Transport(_)
        | SynkError::Io(_)
        | SynkError::Config(_)
        | SynkError::Crypto(_)
        | SynkError::Sanitize(_) => "io",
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
) {
    match establish(&shared, addr, pairing_mode).await {
        Ok(established) => drive(&shared, generation, established).await,
        Err(err) => {
            warn!(error = %err, pairing_mode, "connection attempt failed");
            shared.attempt_failed(generation, &err);
        }
    }
}

async fn establish(
    shared: &Arc<Shared>,
    addr: SocketAddr,
    pairing_mode: bool,
) -> SynkResult<Established> {
    let mut stream = connect_mtls(addr, shared.client_config(pairing_mode)?).await?;

    // Trust is decided from the certificate the TLS session actually presented.
    let trusts_host = lock(&shared.trust).contains(&stream.peer_fingerprint());
    let local = LocalInfo {
        device_id: shared.device_id.clone(),
        device_name: shared.device_name.clone(),
        udp_port: 0,
    };
    let prompt = Prompt {
        shared: Arc::clone(shared),
    };
    let outcome = handshake(
        &mut stream,
        Role::Phone,
        &local,
        trusts_host,
        shared.identity.fingerprint_sha256,
        &prompt,
    )
    .await?;
    remember_host(shared, &outcome, addr).await?;

    let udp = UdpInputSender::connect(
        SocketAddr::new(addr.ip(), outcome.peer_udp_port),
        &outcome.udp_key,
    )?;
    let (reader, writer) = stream.into_split();
    Ok(Established {
        outcome,
        udp,
        reader,
        writer,
        host_ip: addr.ip(),
    })
}

/// Pin the host if it was just paired, otherwise refresh where it was last reached. The trust store
/// writes its file, so this runs on a blocking thread rather than on the engine's only worker.
#[expect(
    clippy::significant_drop_tightening,
    reason = "the trust guard is the blocking closure's whole scope and its result is the guarded call's"
)]
async fn remember_host(
    shared: &Arc<Shared>,
    outcome: &HandshakeOutcome,
    addr: SocketAddr,
) -> SynkResult<()> {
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
            trust.pin(&peer_id, &peer_name, &peer_fp, &ip, addr.port())
        } else {
            if let Err(err) = trust.update_endpoint(&peer_fp, &ip, addr.port()) {
                warn!(error = %err, "could not remember the host's address");
            }
            Ok(())
        }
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
    } = established;
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        rtt_us,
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
    let link = Arc::new(Link {
        peer_fp: outcome.peer_fp,
        host_name: outcome.peer_name,
        host_ip: host_ip.to_string(),
        pointer: Arc::new(PointerLink::new(udp, Arc::clone(&shared.telemetry))),
        hi,
        jobs: jobs_tx,
        closed: closed.clone(),
        rtt_us,
        pending: Pending::new(),
    });
    if !shared.install_link(generation, Arc::clone(&link)) {
        closed.close();
        return;
    }

    let end = pump(
        shared,
        &link,
        &bulk,
        &mut incoming,
        &mut jobs,
        &receiver,
        &mut closed,
    )
    .await;
    let (code, reason) = end_reason(&end);
    shared.end_session(generation, code, &reason);
}

/// Serve the session until it ends: incoming frames, one outbound transfer at a time, and the
/// periodic latency report.
async fn pump(
    shared: &Arc<Shared>,
    link: &Arc<Link>,
    bulk: &mpsc::Sender<BulkItem>,
    incoming: &mut mpsc::Receiver<ControlFrame>,
    jobs: &mut mpsc::Receiver<OutJob>,
    receiver: &mpsc::Sender<ControlFrame>,
    closed: &mut SessionClosed,
) -> Arc<SessionEnd> {
    let mut latency = interval_at(Instant::now() + LATENCY_EVERY, LATENCY_EVERY);
    latency.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut sending: Option<Sending<'_>> = None;
    loop {
        tokio::select! {
            end = closed.wait() => return end,
            frame = incoming.recv() => match frame {
                Some(frame) => on_frame(shared, link, receiver, &mut sending, frame).await,
                None => return closed.wait().await,
            },
            Some(job) = jobs.recv(), if sending.is_none() => {
                sending = Some(start_job(shared, bulk, job));
            }
            (id, result) = stream_transfer(&mut sending), if sending.is_some() => {
                sending = None;
                if let Err(err) = result {
                    link.finish_transfer(&shared.events, id, false, &failure_reason(&err));
                }
            }
            _ = latency.tick() => {
                let rtt_us = link.rtt_us.load(Ordering::Relaxed);
                if rtt_us != 0 {
                    shared.events.push(Event::LatencySample { rtt_us });
                }
            }
        }
    }
}

async fn on_frame(
    shared: &Arc<Shared>,
    link: &Link,
    receiver: &mpsc::Sender<ControlFrame>,
    sending: &mut Option<Sending<'_>>,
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
        ControlFrame::TransferOffer { .. }
        | ControlFrame::TransferChunk { .. }
        | ControlFrame::TransferComplete { .. } => {
            let _ = receiver.send(frame).await;
        }
        ControlFrame::TransferCancel { transfer_id } => {
            if is_sending(sending.as_ref(), transfer_id) {
                *sending = None;
            }
            link.finish_transfer(&shared.events, transfer_id, false, "cancelled by the PC");
            let _ = receiver.send(frame).await;
        }
        ControlFrame::TransferResult {
            transfer_id,
            ok,
            reason,
        } => {
            // A refusal can arrive while the file is still streaming: stop sending it.
            if is_sending(sending.as_ref(), transfer_id) {
                *sending = None;
            }
            link.finish_transfer(&shared.events, transfer_id, ok, &reason);
        }
        other => debug!(frame = other.kind_name(), "ignored an unexpected frame"),
    }
}

fn is_sending(sending: Option<&Sending<'_>>, transfer_id: u64) -> bool {
    sending.is_some_and(|(id, _)| *id == transfer_id)
}

fn start_job<'a>(
    shared: &Arc<Shared>,
    bulk: &'a mpsc::Sender<BulkItem>,
    job: OutJob,
) -> Sending<'a> {
    let OutJob {
        id,
        kind,
        name,
        file,
        total,
    } = job;
    let progress = progress_reporter(Arc::clone(shared), id, name.clone(), total);
    let file = tokio::fs::File::from_std(file);
    (
        id,
        Box::pin(async move { send_transfer(bulk, id, kind, &name, file, total, progress).await }),
    )
}

/// Reports sent bytes as `TransferProgress`, at most four times a second.
fn progress_reporter(
    shared: Arc<Shared>,
    transfer_id: u64,
    file_name: String,
    total_bytes: u64,
) -> impl FnMut(u64) {
    const EVERY: Duration = Duration::from_millis(250);
    let mut last: Option<Instant> = None;
    move |sent_bytes| {
        if last.is_none_or(|at| at.elapsed() >= EVERY) {
            last = Some(Instant::now());
            shared.events.push(Event::TransferProgress {
                transfer_id,
                file_name: file_name.clone(),
                sent_bytes,
                total_bytes,
            });
        }
    }
}

/// Drive the outbound transfer; never resolves when there is none.
async fn stream_transfer(sending: &mut Option<Sending<'_>>) -> (u64, SynkResult<()>) {
    match sending {
        Some((id, transfer)) => (*id, transfer.as_mut().await),
        None => pending().await,
    }
}

fn failure_reason(err: &SynkError) -> String {
    match err {
        SynkError::Io(_) => "could not read the file".to_owned(),
        SynkError::PeerClosed => "disconnected".to_owned(),
        other => other.to_string(),
    }
}

/// Shows the code through an event and waits for `respondPairing`.
struct Prompt {
    shared: Arc<Shared>,
}

impl PairingPrompt for Prompt {
    fn confirm(
        &self,
        peer_name: &str,
        code: &str,
        fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let id = self.shared.next_prompt.fetch_add(1, Ordering::Relaxed);
        let (answer, decision) = oneshot::channel();
        *lock(&self.shared.pairing) = Some((id, answer));
        self.shared.events.push(Event::PairingPrompt {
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
        drop(slot);
        self.shared.events.push(Event::PairingResolved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_variant_maps_to_its_contract_code() {
        let code = |err: SynkError| classify(&err).0;
        assert_eq!(code(SynkError::HandshakeRejected), "handshake_rejected");
        assert_eq!(code(SynkError::PeerMismatch), "peer_mismatch");
        assert_eq!(code(SynkError::PairingRejected), "pairing_failed");
        assert_eq!(code(SynkError::PairingFailed("x")), "pairing_failed");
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
