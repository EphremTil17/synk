//! The real handshake run against itself over loopback mTLS: trust matrix, session-bound SAS,
//! tampering, and the pre-authentication rules.

#![expect(
    clippy::unwrap_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use common::{connect_pair, ScriptedPrompt};
use synk_core::crypto::{
    build_client_config, build_server_config, derive_pairing_code, random_bytes, sas_commitment,
    DeviceIdentity, PeerTrustMode,
};
use synk_core::protocol::{ControlFrame, KeyEventFrame};
use synk_core::session::{
    handshake, HandshakeOutcome, LocalInfo, PairingPrompt, Role, CODE_TIMED_OUT,
};
use synk_core::transport::{accept_mtls, connect_mtls, MtlsPeerStream};
use synk_core::{SynkError, SynkResult};
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

struct Ids {
    phone: DeviceIdentity,
    host: DeviceIdentity,
}

fn ids() -> Ids {
    Ids {
        phone: DeviceIdentity::generate("phone-1").unwrap(),
        host: DeviceIdentity::generate("host-1").unwrap(),
    }
}

fn phone_info() -> LocalInfo {
    LocalInfo {
        device_id: "phone-1".into(),
        device_name: "Pixel".into(),
        udp_port: 0,
        features: 0,
    }
}

fn host_info() -> LocalInfo {
    LocalInfo {
        device_id: "host-1".into(),
        device_name: "PC".into(),
        udp_port: 41722,
        features: 0,
    }
}

type Outcomes = (SynkResult<HandshakeOutcome>, SynkResult<HandshakeOutcome>);

/// Run both roles of the real handshake against each other.
async fn run_pair(
    ids: &Ids,
    phone_trusts: bool,
    host_trusts: bool,
    phone_prompt: Arc<ScriptedPrompt>,
    host_prompt: Arc<ScriptedPrompt>,
) -> Outcomes {
    let mut pair = connect_pair(&ids.phone, &ids.host, phone_trusts, host_trusts).await;
    let (phone_local, host_local) = (phone_info(), host_info());
    let (phone_out, host_out) = tokio::join!(
        handshake(
            &mut pair.phone,
            Role::Phone,
            &phone_local,
            phone_trusts,
            ids.phone.fingerprint_sha256,
            &*phone_prompt,
        ),
        handshake(
            &mut pair.host,
            Role::Host,
            &host_local,
            host_trusts,
            ids.host.fingerprint_sha256,
            &*host_prompt,
        ),
    );
    (phone_out, host_out)
}

#[tokio::test]
async fn trust_matrix_runs_sas_unless_both_sides_already_trust_each_other() {
    for (phone_trusts, host_trusts) in [(true, true), (true, false), (false, true), (false, false)]
    {
        let ids = ids();
        let (pp, hp) = (ScriptedPrompt::new(true), ScriptedPrompt::new(true));
        let (phone, host) = run_pair(&ids, phone_trusts, host_trusts, pp.clone(), hp.clone()).await;
        let (phone, host) = (phone.unwrap(), host.unwrap());
        let case = format!("phone trusts={phone_trusts}, host trusts={host_trusts}");

        let sas_expected = !(phone_trusts && host_trusts);
        assert_eq!(phone.paired_now, sas_expected, "{case}");
        assert_eq!(host.paired_now, sas_expected, "{case}");
        assert_eq!(pp.codes().len(), usize::from(sas_expected), "{case}");
        assert_eq!(hp.codes().len(), usize::from(sas_expected), "{case}");
        if sas_expected {
            let code = &pp.codes()[0];
            assert_eq!(code.len(), 6, "{case}");
            assert!(code.bytes().all(|b| b.is_ascii_digit()), "{case}");
            assert_eq!(
                code,
                &hp.codes()[0],
                "both screens must show the same code: {case}"
            );
        }

        assert_eq!(phone.peer_id, "host-1");
        assert_eq!(phone.peer_name, "PC");
        assert_eq!(phone.peer_udp_port, 41722);
        assert_eq!(phone.peer_fp, ids.host.fingerprint_sha256);
        assert_eq!(host.peer_id, "phone-1");
        assert_eq!(host.peer_fp, ids.phone.fingerprint_sha256);
        assert_eq!(phone.udp_key, host.udp_key, "{case}");
    }
}

#[tokio::test]
async fn one_rejection_fails_pairing_on_both_sides() {
    for (phone_approves, host_approves) in [(false, true), (true, false), (false, false)] {
        let ids = ids();
        let (phone, host) = run_pair(
            &ids,
            false,
            false,
            ScriptedPrompt::new(phone_approves),
            ScriptedPrompt::new(host_approves),
        )
        .await;
        assert!(
            matches!(phone, Err(SynkError::PairingRejected)),
            "phone approves={phone_approves} host approves={host_approves}: {phone:?}"
        );
        assert!(
            matches!(host, Err(SynkError::PairingRejected)),
            "phone approves={phone_approves} host approves={host_approves}: {host:?}"
        );
    }
}

#[tokio::test]
async fn udp_keys_differ_between_sessions() {
    let ids = ids();
    let mut keys = Vec::new();
    for _ in 0..2 {
        let (phone, host) = run_pair(
            &ids,
            true,
            true,
            ScriptedPrompt::new(true),
            ScriptedPrompt::new(true),
        )
        .await;
        let (phone, host) = (phone.unwrap(), host.unwrap());
        assert_eq!(phone.udp_key, host.udp_key);
        keys.push(phone.udp_key);
    }
    assert_ne!(keys[0], keys[1]);
}

/// Host side of the real handshake against a hand-driven phone.
async fn host_against_manual_phone<F, Fut>(manual: F) -> SynkResult<HandshakeOutcome>
where
    F: FnOnce(MtlsPeerStream) -> Fut,
    Fut: Future<Output = ()>,
{
    let ids = ids();
    let pair = connect_pair(&ids.phone, &ids.host, false, false).await;
    let mut host = pair.host;
    let prompt = ScriptedPrompt::new(true);
    let host_local = host_info();
    let ((), outcome) = tokio::join!(
        manual(pair.phone),
        handshake(
            &mut host,
            Role::Host,
            &host_local,
            false,
            ids.host.fingerprint_sha256,
            &*prompt,
        )
    );
    outcome
}

fn hello(knows_peer: bool) -> ControlFrame {
    ControlFrame::Hello {
        device_id: "phone-1".into(),
        device_name: "Pixel".into(),
        udp_port: 0,
        knows_peer,
        app_version: "0.5.0".into(),
        features: 0,
    }
}

#[tokio::test]
async fn tampered_reveal_fails_pairing_on_the_host() {
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        let np = random_bytes::<32>();
        phone
            .send(&ControlFrame::PairCommit {
                commitment: sas_commitment(&np),
            })
            .await
            .unwrap();
        let _nw = phone.recv().await.unwrap();
        let mut other = np;
        other[0] ^= 1;
        phone
            .send(&ControlFrame::PairReveal { nonce: other })
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::PairingFailed(_))),
        "{outcome:?}"
    );
}

/// A host that gets as far as sending `PairNonce` has handed the phone the code. However the phone
/// stops after that, it is a failed pairing attempt.
#[tokio::test]
async fn abandoning_the_pairing_after_the_host_nonce_is_a_pairing_failure() {
    // The phone drops the connection once it has the nonce.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        let np = random_bytes::<32>();
        phone
            .send(&ControlFrame::PairCommit {
                commitment: sas_commitment(&np),
            })
            .await
            .unwrap();
        assert!(matches!(
            phone.recv().await.unwrap(),
            ControlFrame::PairNonce { .. }
        ));
        drop(phone);
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::PairingFailed(_))),
        "{outcome:?}"
    );

    // The phone answers with a handshake frame that is not PairReveal.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        let np = random_bytes::<32>();
        phone
            .send(&ControlFrame::PairCommit {
                commitment: sas_commitment(&np),
            })
            .await
            .unwrap();
        let _nonce = phone.recv().await.unwrap();
        phone
            .send(&ControlFrame::PairConfirm { accepted: true })
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::PairingFailed(_))),
        "{outcome:?}"
    );

    // The phone reveals correctly and then vanishes while the codes are being confirmed.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        let np = random_bytes::<32>();
        phone
            .send(&ControlFrame::PairCommit {
                commitment: sas_commitment(&np),
            })
            .await
            .unwrap();
        let _nonce = phone.recv().await.unwrap();
        phone
            .send(&ControlFrame::PairReveal { nonce: np })
            .await
            .unwrap();
        drop(phone);
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::PairingFailed(_))),
        "{outcome:?}"
    );

    // Before the nonce, the same wrong frame is an ordinary protocol error.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        phone
            .send(&ControlFrame::PairConfirm { accepted: true })
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );
}

/// A host that announces no input port can never receive input: the phone refuses it right after
/// the Hello, before any pairing frame is sent.
#[tokio::test]
async fn a_host_announcing_udp_port_zero_is_refused_before_any_pairing_step() {
    let ids = ids();
    let pair = connect_pair(&ids.phone, &ids.host, false, false).await;
    let (mut phone, mut host) = (pair.phone, pair.host);
    let prompt = ScriptedPrompt::new(true);
    let phone_local = phone_info();
    let (outcome, after) = tokio::join!(
        handshake(
            &mut phone,
            Role::Phone,
            &phone_local,
            false,
            ids.phone.fingerprint_sha256,
            &*prompt,
        ),
        async {
            let _ = host.recv().await.unwrap();
            host.send(&ControlFrame::Hello {
                device_id: "host-1".into(),
                device_name: "PC".into(),
                udp_port: 0,
                knows_peer: false,
                app_version: "0.5.0".into(),
                features: 0,
            })
            .await
            .unwrap();
            // Nothing else may arrive: a PairCommit here would mean the pairing had started.
            tokio::time::timeout(std::time::Duration::from_millis(300), host.recv()).await
        }
    );
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );
    assert!(after.is_err(), "the phone sent {after:?} after the Hello");
    assert!(prompt.codes().is_empty(), "no code may be shown");
}

/// Tells when the code is on screen, then waits for an answer that never comes, or accepts it.
struct SeenPrompt {
    shown: Arc<Notify>,
    /// Wait for the other side's code first, then let the clock run out.
    unanswered: bool,
}

impl PairingPrompt for SeenPrompt {
    fn confirm(
        &self,
        _: &str,
        _: &str,
        _: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async move {
            if self.unanswered {
                self.shown.notified().await;
                // From here tokio's clock jumps to the next timer whenever nothing else is left
                // to do.
                tokio::time::pause();
                std::future::pending::<()>().await;
            }
            self.shown.notify_one();
            true
        })
    }
}

/// A code nobody answers on the phone ends its pairing as failed, not as a network error, and says
/// that the code timed out. The PC accepted it meanwhile.
#[tokio::test]
async fn a_code_that_times_out_on_the_phone_is_a_failed_pairing() {
    let ids = ids();
    let mut pair = connect_pair(&ids.phone, &ids.host, false, false).await;
    let shown = Arc::new(Notify::new());
    let prompt = |unanswered| SeenPrompt {
        shown: Arc::clone(&shown),
        unanswered,
    };
    let (phone_local, host_local) = (phone_info(), host_info());
    let (phone_prompt, host_prompt) = (prompt(true), prompt(false));
    let (phone, host) = tokio::join!(
        handshake(
            &mut pair.phone,
            Role::Phone,
            &phone_local,
            false,
            ids.phone.fingerprint_sha256,
            &phone_prompt,
        ),
        handshake(
            &mut pair.host,
            Role::Host,
            &host_local,
            false,
            ids.host.fingerprint_sha256,
            &host_prompt,
        ),
    );
    assert!(
        matches!(phone, Err(SynkError::PairingFailed(CODE_TIMED_OUT))),
        "{phone:?}"
    );
    assert!(host.is_err(), "nothing was paired: {host:?}");
}

/// A PC that never answers the Hello is still a timeout: no code was shown.
#[tokio::test]
async fn a_timeout_before_the_code_stays_a_timeout() {
    let ids = ids();
    let mut pair = connect_pair(&ids.phone, &ids.host, false, false).await;
    let prompt = ScriptedPrompt::new(true);
    tokio::time::pause();
    let phone = handshake(
        &mut pair.phone,
        Role::Phone,
        &phone_info(),
        false,
        ids.phone.fingerprint_sha256,
        &*prompt,
    )
    .await;
    assert!(matches!(phone, Err(SynkError::Timeout(_))), "{phone:?}");
    assert!(prompt.codes().is_empty(), "no code may be shown");
}

#[tokio::test]
async fn the_outcome_never_prints_the_udp_key() {
    let ids = ids();
    let (phone, _) = run_pair(
        &ids,
        true,
        true,
        ScriptedPrompt::new(true),
        ScriptedPrompt::new(true),
    )
    .await;
    let outcome = phone.unwrap();
    assert!(outcome.udp_key.iter().any(|&b| b != 0));
    let shown = format!("{outcome:?}\n{outcome:#?}");
    assert!(!shown.contains(&hex::encode(outcome.udp_key)));
    assert!(!shown.contains(&format!("{:?}", outcome.udp_key)));
    let decimal = outcome.udp_key.map(|b| b.to_string()).join(", ");
    assert!(!shown.contains(&decimal));
    assert!(shown.contains("paired_now"), "{shown}");
}

#[tokio::test]
async fn control_frames_before_the_handshake_completes_are_rejected() {
    // Right after the TLS handshake.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone
            .send(&ControlFrame::KeyEvent(KeyEventFrame {
                text: "rm -rf".into(),
                virtual_key: 0,
                is_down: true,
            }))
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );

    // In the middle of the SAS exchange.
    let outcome = host_against_manual_phone(|mut phone| async move {
        phone.send(&hello(false)).await.unwrap();
        let _ = phone.recv().await.unwrap();
        phone
            .send(&ControlFrame::Ping { timestamp_us: 1 })
            .await
            .unwrap();
    })
    .await;
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );

    // The phone refuses a post-auth frame from a host that is still handshaking.
    let ids = ids();
    let pair = connect_pair(&ids.phone, &ids.host, true, true).await;
    let (mut phone, mut host) = (pair.phone, pair.host);
    let prompt = ScriptedPrompt::new(true);
    let phone_local = phone_info();
    let (outcome, ()) = tokio::join!(
        handshake(
            &mut phone,
            Role::Phone,
            &phone_local,
            true,
            ids.phone.fingerprint_sha256,
            &*prompt,
        ),
        async {
            let _ = host.recv().await.unwrap();
            host.send(&ControlFrame::Ping { timestamp_us: 1 })
                .await
                .unwrap();
        }
    );
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );
}

/// Build a raw v4 `Hello` wire frame with an arbitrary `app_version` (bypassing the local
/// encoder's 32-byte limit, like a hostile or future peer).
fn raw_hello_frame(app_version: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    let push_str = |buf: &mut Vec<u8>, s: &str| {
        let len = u16::try_from(s.len()).unwrap();
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(s.as_bytes());
    };
    push_str(&mut payload, "phone-1");
    push_str(&mut payload, "Pixel");
    payload.extend_from_slice(&0u16.to_be_bytes());
    payload.push(1); // knows_peer = true
    push_str(&mut payload, app_version);
    payload.extend_from_slice(&0u32.to_be_bytes());

    let mut frame = vec![0x53, 0x59, 4, 1];
    frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

#[tokio::test]
async fn hello_app_version_strips_control_chars_and_caps_at_32_bytes_without_failing() {
    let long_ascii = "v".repeat(300);
    let long_utf8 = "é".repeat(150); // 300 bytes
    let cases = [
        ("0.5\u{0}\u{1b}[31m\n.0", "0.5[31m.0".to_owned()),
        ("0.5\u{202e}.0", "0.5.0".to_owned()),
        (long_ascii.as_str(), "v".repeat(32)),
        (long_utf8.as_str(), "é".repeat(16)),
    ];
    for (sent, expected) in cases {
        let ids = ids();
        let server_cfg = build_server_config(
            &ids.host,
            PeerTrustMode::Pinned([ids.phone.fingerprint_sha256].into()),
        )
        .unwrap();
        let client_cfg = build_client_config(
            &ids.phone,
            PeerTrustMode::Pinned([ids.host.fingerprint_sha256].into()),
        )
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let bytes = raw_hello_frame(sent);

        let phone_task = tokio::spawn(async move {
            let tcp = TcpStream::connect(addr).await.unwrap();
            let name = rustls::pki_types::ServerName::try_from("synk.local").unwrap();
            let mut tls = tokio_rustls::TlsConnector::from(client_cfg)
                .connect(name, tcp)
                .await
                .unwrap();
            tls.write_all(&bytes).await.unwrap();
            tls.flush().await.unwrap();
            // Keep stream alive until host finishes its handshake.
            let mut drain = [0u8; 256];
            let _ = tokio::io::AsyncReadExt::read(&mut tls, &mut drain).await;
        });

        let (tcp, _) = listener.accept().await.unwrap();
        let mut host = accept_mtls(tcp, server_cfg).await.unwrap();
        let prompt = ScriptedPrompt::new(true);
        let outcome = handshake(
            &mut host,
            Role::Host,
            &host_info(),
            true,
            ids.host.fingerprint_sha256,
            &*prompt,
        )
        .await
        .unwrap_or_else(|err| panic!("handshake failed for {sent:?}: {err}"));
        phone_task.abort();
        assert_eq!(outcome.peer_app_version, expected, "sent {sent:?}");
        assert!(outcome.peer_app_version.len() <= 32);
        assert!(!outcome.peer_app_version.chars().any(char::is_control));
    }
}

#[tokio::test]
async fn hello_with_control_characters_or_empty_id_is_rejected() {
    for (id, name) in [
        ("", "Pixel"),
        ("phone-1", "Pi\u{7}xel"),
        ("pho\nne", "Pixel"),
    ] {
        let outcome = host_against_manual_phone(|mut phone| async move {
            phone
                .send(&ControlFrame::Hello {
                    device_id: id.into(),
                    device_name: name.into(),
                    udp_port: 0,
                    knows_peer: false,
                    app_version: "0.5.0".into(),
                    features: 0,
                })
                .await
                .unwrap();
        })
        .await;
        assert!(
            matches!(outcome, Err(SynkError::Protocol(_))),
            "{id:?}/{name:?}: {outcome:?}"
        );
    }
}

/// Raw bytes over a real TLS connection to a host that runs the handshake.
async fn host_against_raw_bytes(bytes: Vec<u8>) -> SynkResult<HandshakeOutcome> {
    let ids = ids();
    let server_cfg = build_server_config(&ids.host, PeerTrustMode::PairingOnly).unwrap();
    let client_cfg = build_client_config(&ids.phone, PeerTrustMode::PairingOnly).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let attacker = tokio::spawn(async move {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("synk.local").unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(client_cfg)
            .connect(name, tcp)
            .await
            .unwrap();
        tls.write_all(&bytes).await.unwrap();
        tls.flush().await.unwrap();
        std::future::pending::<()>().await;
    });

    let (tcp, _) = listener.accept().await.unwrap();
    let mut host = accept_mtls(tcp, server_cfg).await.unwrap();
    let prompt = ScriptedPrompt::new(true);
    let outcome = handshake(
        &mut host,
        Role::Host,
        &host_info(),
        false,
        ids.host.fingerprint_sha256,
        &*prompt,
    )
    .await;
    attacker.abort();
    outcome
}

#[tokio::test]
async fn hostile_headers_are_rejected_during_the_handshake() {
    let header = |version: u8, kind: u8, len: u32| {
        let mut h = vec![0x53, 0x59, version, kind];
        h.extend_from_slice(&len.to_be_bytes());
        h
    };
    // A Hello announcing ~4 GiB: refused from the header alone.
    let outcome = host_against_raw_bytes(header(4, 1, u32::MAX)).await;
    assert!(
        matches!(outcome, Err(SynkError::Protocol(_))),
        "{outcome:?}"
    );
    // A10: a v2 peer gets a version error that names both versions.
    let outcome = host_against_raw_bytes(header(2, 1, 10)).await;
    let Err(err @ SynkError::ProtocolVersion(2)) = outcome else {
        panic!("{outcome:?}");
    };
    let text = err.to_string();
    assert!(
        text.contains("version 2") && text.contains("version 4") && text.contains("other device"),
        "{text}"
    );
}

#[tokio::test]
async fn silent_peer_times_out_after_the_hello_deadline() {
    let ids = ids();
    let pair = connect_pair(&ids.phone, &ids.host, false, false).await;
    let (_phone_kept_open, mut host) = (pair.phone, pair.host);
    let prompt = ScriptedPrompt::new(true);
    let outcome = handshake(
        &mut host,
        Role::Host,
        &host_info(),
        false,
        ids.host.fingerprint_sha256,
        &*prompt,
    )
    .await;
    assert!(matches!(outcome, Err(SynkError::Timeout(_))), "{outcome:?}");
}

#[tokio::test]
async fn relayed_pairing_shows_different_codes_because_the_code_is_bound_to_the_tls_session() {
    // phone <-> relay and relay <-> host are two independent TLS sessions.
    let phone_id = DeviceIdentity::generate("phone-1").unwrap();
    let relay_id = DeviceIdentity::generate("relay").unwrap();
    let host_id = DeviceIdentity::generate("host-1").unwrap();
    let phone_side = connect_pair(&phone_id, &relay_id, false, false).await;
    let host_side = connect_pair(&relay_id, &host_id, false, false).await;

    let label = b"EXPORTER-synk-sas-v2";
    let phone_ekm = phone_side.phone.export_key(label).unwrap();
    let host_ekm = host_side.host.export_key(label).unwrap();
    assert_eq!(phone_ekm, phone_side.host.export_key(label).unwrap());
    assert_eq!(host_ekm, host_side.phone.export_key(label).unwrap());
    assert_ne!(
        phone_ekm, host_ekm,
        "separate TLS sessions export different keys"
    );

    // The relay forwards both nonces and both fingerprints verbatim, yet the codes differ.
    let (fp_phone, fp_host) = (phone_id.fingerprint_sha256, host_id.fingerprint_sha256);
    let (np, nw) = (random_bytes::<32>(), random_bytes::<32>());
    let on_phone = derive_pairing_code(&phone_ekm, &fp_phone, &fp_host, &np, &nw);
    let on_host = derive_pairing_code(&host_ekm, &fp_phone, &fp_host, &np, &nw);
    assert_ne!(on_phone, on_host);
}

/// The host's verifier rejected the phone's certificate: that is the host's own decision
/// (`PeerMismatch`), and the phone only learns of it from the host's alert (`HandshakeRejected`).
#[tokio::test]
async fn an_untrusted_phone_gets_the_alert_and_the_host_a_peer_mismatch() {
    let ids = ids();
    let stranger = DeviceIdentity::generate("stranger").unwrap();
    let server_cfg = build_server_config(
        &ids.host,
        PeerTrustMode::Pinned(std::collections::HashSet::default()),
    )
    .unwrap();
    let client_cfg = build_client_config(&stranger, PeerTrustMode::PairingOnly).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_mtls(tcp, server_cfg).await.map(|_| ())
    });
    let mut phone = connect_mtls(addr, client_cfg).await.unwrap();
    assert!(matches!(
        server.await.unwrap(),
        Err(SynkError::PeerMismatch)
    ));
    assert!(matches!(
        phone.recv().await,
        Err(SynkError::HandshakeRejected)
    ));
}

/// The phone is pinned to another host's fingerprint: it rejects the certificate itself
/// (`PeerMismatch`) and the host only sees the phone's alert (`HandshakeRejected`).
#[tokio::test]
async fn a_phone_pinned_to_another_host_gets_a_peer_mismatch_and_the_host_the_alert() {
    let ids = ids();
    let other_host = DeviceIdentity::generate("host-2").unwrap();
    let server_cfg = build_server_config(&ids.host, PeerTrustMode::PairingOnly).unwrap();
    let client_cfg = build_client_config(
        &ids.phone,
        PeerTrustMode::Pinned([other_host.fingerprint_sha256].into()),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_mtls(tcp, server_cfg).await.map(|_| ())
    });
    assert!(matches!(
        connect_mtls(addr, client_cfg).await,
        Err(SynkError::PeerMismatch)
    ));
    assert!(matches!(
        server.await.unwrap(),
        Err(SynkError::HandshakeRejected)
    ));
}
