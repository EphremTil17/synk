//! Hello exchange, session-bound SAS pairing and UDP key derivation, run once per connection by
//! both platforms.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::time::{sleep, timeout};

use crate::crypto::{derive_pairing_code, random_bytes, sas_commitment};
use crate::error::{SynkError, SynkResult};
use crate::protocol::ControlFrame;
use crate::transport::MtlsPeerStream;
use crate::APP_VERSION;

const STEP_TIMEOUT: Duration = Duration::from_secs(10);
/// Overall cap on every connection's handshake steps before any pairing prompt.
///
/// It covers Hello, and the nonce commit and reveal when pairing, trusted or not, so a stalling
/// peer cannot hold a connection, or the host's single untrusted-handshake slot, longer than this.
pub const PRE_PROMPT_TIMEOUT: Duration = Duration::from_secs(12);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
const PAIRING_TIMEOUT: Duration = Duration::from_secs(90);

const SAS_EXPORTER_LABEL: &[u8] = b"EXPORTER-synk-sas-v2";
const UDP_EXPORTER_LABEL: &[u8] = b"EXPORTER-synk-udp-v2";

/// Why a pairing ends on the phone when nobody answers the code on its screen in time.
pub const CODE_TIMED_OUT: &str = "the code timed out; pair again";

const MAX_ID_BYTES: usize = 128;

/// UI hook: show the 6-digit code and report whether the user confirmed it matches the other device.
/// Dropping the returned future (the remote side decided, or the session ended) closes the prompt.
pub trait PairingPrompt: Send + Sync {
    /// Whether this side may start the code check at all. When it says no and the two devices do
    /// not both know each other, the handshake ends as `HandshakeRejected` right after the Hellos.
    fn may_pair(&self) -> bool {
        true
    }

    fn confirm(
        &self,
        peer_name: &str,
        code: &str,
        fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>>;
}

/// What this side tells the peer about itself in `Hello`.
pub struct LocalInfo {
    pub device_id: String,
    pub device_name: String,
    /// The host's UDP input port; the phone sends 0.
    pub udp_port: u16,
    /// Feature bits carried in `Hello.features` (e.g. `FEATURE_USER_INITIATED`).
    pub features: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Phone,
    Host,
}

pub struct HandshakeOutcome {
    pub peer_id: String,
    pub peer_name: String,
    pub peer_fp: [u8; 32],
    pub peer_udp_port: u16,
    /// The peer's app version from its `Hello` ("0.5.0").
    pub peer_app_version: String,
    /// The peer's feature bits from its `Hello`.
    pub peer_features: u32,
    /// Both users confirmed the code just now: the caller must pin `peer_fp`.
    pub paired_now: bool,
    /// Phone-to-host UDP input key, derived from this TLS session; no frame carries it.
    pub udp_key: [u8; 32],
}

/// Everything but the session key, which must never reach a log.
impl std::fmt::Debug for HandshakeOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandshakeOutcome")
            .field("peer_id", &self.peer_id)
            .field("peer_name", &self.peer_name)
            .field("peer_fp", &hex::encode(self.peer_fp))
            .field("peer_udp_port", &self.peer_udp_port)
            .field("peer_app_version", &self.peer_app_version)
            .field("peer_features", &self.peer_features)
            .field("paired_now", &self.paired_now)
            .field("udp_key", &"<redacted>")
            .finish()
    }
}

struct PeerHello {
    id: String,
    name: String,
    udp_port: u16,
    knows_peer: bool,
    app_version: String,
    features: u32,
}

/// Run the handshake on a freshly connected, mutually authenticated stream. The phone sends first.
///
/// Each side's `Hello` carries this build's `APP_VERSION` and no feature bits. A host whose first
/// frame has another protocol version answers with its own version before it fails.
///
/// The caller pins the peer iff `paired_now`. A host that has to run SAS without trusting the
/// peer relies on its TLS verifier having accepted the peer only while pairing mode is open.
pub async fn handshake(
    stream: &mut MtlsPeerStream,
    role: Role,
    local: &LocalInfo,
    local_trusts_peer: bool,
    local_fp: [u8; 32],
    prompt: &dyn PairingPrompt,
) -> SynkResult<HandshakeOutcome> {
    let hello = ControlFrame::Hello {
        device_id: local.device_id.clone(),
        device_name: local.device_name.clone(),
        udp_port: local.udp_port,
        knows_peer: local_trusts_peer,
        app_version: APP_VERSION.to_owned(),
        features: local.features,
    };
    let (peer, peer_fp, need_sas, nonces) = timeout(PRE_PROMPT_TIMEOUT, async {
        let peer = match role {
            Role::Phone => {
                stream.send(&hello).await?;
                recv_hello(stream).await?
            }
            Role::Host => {
                let peer = match recv_hello(stream).await {
                    Err(err @ SynkError::ProtocolVersion(_)) => {
                        let _ = timeout(STEP_TIMEOUT, stream.send_version_answer()).await;
                        return Err(err);
                    }
                    other => other?,
                };
                stream.send(&hello).await?;
                peer
            }
        };
        if role == Role::Phone && peer.udp_port == 0 {
            return Err(SynkError::Protocol(
                "the host announced no input port".into(),
            ));
        }

        let peer_fp = stream.peer_fingerprint();
        let need_sas = !(local_trusts_peer && peer.knows_peer);
        if need_sas && !prompt.may_pair() {
            return Err(SynkError::HandshakeRejected);
        }
        let nonces = if need_sas {
            Some(exchange_nonces(stream, role).await?)
        } else {
            None
        };
        Ok((peer, peer_fp, need_sas, nonces))
    })
    .await
    .map_err(|_| SynkError::Timeout("handshake"))??;

    if let Some((np, nw)) = nonces {
        let (fp_phone, fp_host) = match role {
            Role::Phone => (local_fp, peer_fp),
            Role::Host => (peer_fp, local_fp),
        };
        let confirmed = async {
            let ekm = stream.export_key(SAS_EXPORTER_LABEL)?;
            let code = derive_pairing_code(&ekm, &fp_phone, &fp_host, &np, &nw);
            let short = hex::encode(peer_fp);
            confirm_both(stream, prompt, &peer.name, &code, &short[..12]).await
        };
        // The host has handed out the code by now: whatever ends the pairing from here on counts as
        // a failed attempt, except the user's or the phone's explicit "no".
        confirmed.await.map_err(|err| match err {
            SynkError::PairingRejected | SynkError::PairingFailed(_) => err,
            _ if role == Role::Host => SynkError::PairingFailed("pairing did not complete"),
            SynkError::Timeout(_) => SynkError::PairingFailed(CODE_TIMED_OUT),
            _ => err,
        })?;
    }

    Ok(HandshakeOutcome {
        peer_id: peer.id,
        peer_name: peer.name,
        peer_fp,
        peer_udp_port: peer.udp_port,
        peer_app_version: peer.app_version,
        peer_features: peer.features,
        paired_now: need_sas,
        udp_key: stream.export_key(UDP_EXPORTER_LABEL)?,
    })
}

/// Receive one frame within `limit`. The stream itself refuses any non-handshake kind before the
/// handshake completes (see `MtlsPeerStream`).
async fn recv_pre_auth(
    stream: &mut MtlsPeerStream,
    limit: Duration,
    step: &'static str,
) -> SynkResult<ControlFrame> {
    timeout(limit, stream.recv())
        .await
        .map_err(|_| SynkError::Timeout(step))?
}

fn unexpected(frame: &ControlFrame, wanted: &str) -> SynkError {
    SynkError::Protocol(format!(
        "expected {wanted}, got {} during the handshake",
        frame.kind_name()
    ))
}

async fn recv_hello(stream: &mut MtlsPeerStream) -> SynkResult<PeerHello> {
    match recv_pre_auth(stream, STEP_TIMEOUT, "Hello").await? {
        ControlFrame::Hello {
            device_id,
            device_name,
            udp_port,
            knows_peer,
            app_version,
            features,
        } => {
            validate_hello_text(&device_id, &device_name)?;
            Ok(PeerHello {
                id: device_id,
                name: device_name,
                udp_port,
                knows_peer,
                app_version,
                features,
            })
        }
        other => Err(unexpected(&other, "Hello")),
    }
}

fn validate_hello_text(device_id: &str, device_name: &str) -> SynkResult<()> {
    if device_id.is_empty()
        || device_id.len() > MAX_ID_BYTES
        || device_id.chars().any(char::is_control)
        || device_name.chars().any(char::is_control)
    {
        return Err(SynkError::Protocol(
            "invalid device identity in Hello".into(),
        ));
    }
    Ok(())
}

/// Commit-then-reveal: the phone commits to `np` before it sees `nw`, so neither side can steer the
/// code. Returns `(np, nw)`.
async fn exchange_nonces(
    stream: &mut MtlsPeerStream,
    role: Role,
) -> SynkResult<([u8; 32], [u8; 32])> {
    match role {
        Role::Phone => {
            let np = random_bytes::<32>();
            stream
                .send(&ControlFrame::PairCommit {
                    commitment: sas_commitment(&np),
                })
                .await?;
            let nw = match recv_pre_auth(stream, STEP_TIMEOUT, "PairNonce").await? {
                ControlFrame::PairNonce { nonce } => nonce,
                other => return Err(unexpected(&other, "PairNonce")),
            };
            stream.send(&ControlFrame::PairReveal { nonce: np }).await?;
            Ok((np, nw))
        }
        Role::Host => {
            let commitment = match recv_pre_auth(stream, STEP_TIMEOUT, "PairCommit").await? {
                ControlFrame::PairCommit { commitment } => commitment,
                other => return Err(unexpected(&other, "PairCommit")),
            };
            let nw = random_bytes::<32>();
            stream.send(&ControlFrame::PairNonce { nonce: nw }).await?;
            // From here the phone knows the code. Walking away without revealing must count as a
            // failed pairing attempt, whatever form it takes, so it can be limited and shown.
            let np = match recv_pre_auth(stream, STEP_TIMEOUT, "PairReveal").await {
                Ok(ControlFrame::PairReveal { nonce }) => nonce,
                Ok(_) => return Err(SynkError::PairingFailed("expected PairReveal")),
                Err(_) => {
                    return Err(SynkError::PairingFailed(
                        "the peer did not reveal its nonce",
                    ))
                }
            };
            if sas_commitment(&np) != commitment {
                return Err(SynkError::PairingFailed("nonce does not match commitment"));
            }
            Ok((np, nw))
        }
    }
}

/// Ask the local user and wait for the remote decision concurrently. Each side sends its own
/// decision as soon as it has one, without waiting for the other's. Ok only when both accepted.
async fn confirm_both(
    stream: &mut MtlsPeerStream,
    prompt: &dyn PairingPrompt,
    peer_name: &str,
    code: &str,
    fingerprint_short: &str,
) -> SynkResult<()> {
    let local = timeout(
        PROMPT_TIMEOUT,
        prompt.confirm(peer_name, code, fingerprint_short),
    );
    let overall = sleep(PAIRING_TIMEOUT);
    tokio::pin!(local, overall);
    let mut local_accepted = false;
    let mut remote_accepted = false;

    while !(local_accepted && remote_accepted) {
        tokio::select! {
            decision = &mut local, if !local_accepted => {
                stream.send(&ControlFrame::PairConfirm { accepted: matches!(decision, Ok(true)) }).await?;
                match decision {
                    Ok(true) => local_accepted = true,
                    Ok(false) => return Err(SynkError::PairingRejected),
                    Err(_) => return Err(SynkError::Timeout("pairing confirmation")),
                }
            }
            frame = stream.recv(), if !remote_accepted => {
                match frame? {
                    ControlFrame::PairConfirm { accepted: true } => remote_accepted = true,
                    ControlFrame::PairConfirm { accepted: false } => return Err(SynkError::PairingRejected),
                    other => return Err(unexpected(&other, "PairConfirm")),
                }
            }
            () = &mut overall => return Err(SynkError::Timeout("pairing")),
        }
    }
    Ok(())
}
