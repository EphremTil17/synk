//! The daemon against a real phone-side client from `synk-core`, over loopback mTLS.

use std::collections::HashSet;
use std::future::Future;
use std::io::Cursor;
use std::net::{SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use synk_core::crypto::{build_client_config, random_bytes, PeerTrustMode};
use synk_core::host_input::InputSink;
use synk_core::logging::file_sink::RotatingFileWriter;
use synk_core::protocol::{
    ClipboardTextFrame, ControlFrame, InputState, KeyEventFrame, TransferKind,
};
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, LocalInfo, PairingPrompt, Role, Session, SessionEnd,
    SessionHandles,
};
use synk_core::transfer::{OutgoingFile, TransferSender};
use synk_core::transport::{connect_mtls, MtlsPeerStream, UdpInputSender};
use tokio::net::TcpListener;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

use super::server::{forward_item, serve, start, Listen, Services};
use super::transfers::{ClipboardWriter, SanitizeOnly};
use super::*;
use crate::clipboard::LocalClipboardItem;
use crate::notify::{Notifier, Received};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("synk-daemon-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The phone's side of the pairing dialog: approves after a short delay.
struct Approve;

impl PairingPrompt for Approve {
    fn confirm(
        &self,
        _peer_name: &str,
        _code: &str,
        _fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            true
        })
    }
}

/// Stands in for `SendInput`: counts what would have been injected into the desktop.
#[derive(Clone, Default)]
struct RecordingSink(Arc<AtomicU64>);

impl InputSink for RecordingSink {
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        self.0.fetch_add(inputs.len() as u64, Ordering::Relaxed);
        u32::try_from(inputs.len()).unwrap()
    }
}

/// Services for tests: no WLAN switching, no clipboard watching, input into `sink`.
fn isolated(sink: &RecordingSink) -> Services {
    let sink = sink.clone();
    Services::isolated(move || Box::new(sink.clone()))
}

struct Harness {
    state: Arc<DaemonState>,
    addr: SocketAddr,
    phone: DeviceIdentity,
    dir: TempDir,
}

fn local_info() -> LocalInfo {
    LocalInfo {
        device_id: "phone-1".into(),
        device_name: "Test Phone".into(),
        udp_port: 0,
    }
}

/// Connect `phone` to the daemon at `addr` and run the phone side of the handshake.
async fn connect_as(
    addr: SocketAddr,
    host_fp: [u8; 32],
    phone: &DeviceIdentity,
    trusts_host: bool,
) -> SynkResult<(MtlsPeerStream, HandshakeOutcome)> {
    let trust = if trusts_host {
        PeerTrustMode::Pinned(HashSet::from([host_fp]))
    } else {
        PeerTrustMode::PairingOnly
    };
    let mut stream = connect_mtls(addr, build_client_config(phone, trust)?).await?;
    let outcome = handshake(
        &mut stream,
        Role::Phone,
        &local_info(),
        trusts_host,
        phone.fingerprint_sha256,
        &Approve,
    )
    .await?;
    Ok((stream, outcome))
}

/// A daemon serving on an ephemeral loopback port. With `pinned` the phone is already paired.
async fn harness(tag: &str, pinned: bool) -> Harness {
    harness_with(tag, pinned, isolated(&RecordingSink::default())).await
}

async fn harness_with(tag: &str, pinned: bool, services: Services) -> Harness {
    let dir = TempDir::new(tag);
    let state =
        DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).expect("daemon state");
    // No input socket runs here; a phone refuses a host that announces port 0, so announce one.
    state.input.set_port(41722);
    let phone = DeviceIdentity::generate("phone-1").unwrap();
    if pinned {
        state
            .pin_peer(
                "phone-1".into(),
                "Test Phone".into(),
                phone.fingerprint_sha256,
            )
            .unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(Arc::clone(&state), listener, Arc::new(services)));
    Harness {
        state,
        addr,
        phone,
        dir,
    }
}

impl Harness {
    async fn connect_raw(
        &self,
        phone: &DeviceIdentity,
        trusts_host: bool,
    ) -> SynkResult<(MtlsPeerStream, HandshakeOutcome)> {
        connect_as(
            self.addr,
            self.state.identity.fingerprint_sha256,
            phone,
            trusts_host,
        )
        .await
    }

    /// Connect as the already paired phone and start its session.
    async fn connect(&self) -> SynkResult<(SessionHandles, HandshakeOutcome)> {
        let (stream, outcome) = self.connect_raw(&self.phone, true).await?;
        let (reader, writer) = stream.into_split();
        Ok((Session::start(reader, writer), outcome))
    }

    fn downloads(&self) -> PathBuf {
        self.dir.0.join("downloads")
    }
}

async fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The next `TransferResult` the host sends, as `(ok, reason)`.
async fn next_result(phone: &mut SessionHandles) -> (bool, String) {
    let received = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult { ok, reason, .. }) => return (ok, reason),
                Some(_) => {}
                None => panic!("the session ended while waiting for a result"),
            }
        }
    })
    .await;
    received.expect("no TransferResult within 5 s")
}

async fn offer(phone: &SessionHandles, id: u64, name: &str, size: u64) {
    let frame = ControlFrame::TransferOffer {
        transfer_id: id,
        kind: TransferKind::File,
        to_clipboard: false,
        file_key: random_bytes(),
        name: name.into(),
        size,
        mtime_ms: 0,
        group: None,
    };
    phone.bulk.send(BulkItem::Frame(frame)).await.unwrap();
}

/// Send `bytes` from the test phone the way the app does, and return the host's verdict.
async fn send(
    phone: &mut SessionHandles,
    id: u64,
    kind: TransferKind,
    name: &str,
    bytes: Vec<u8>,
) -> (bool, String) {
    let file = OutgoingFile::file(id, kind, random_bytes(), name, Arc::new(bytes));
    send_file(phone, file).await
}

/// Send `file` from the test phone and wait for the host's `TransferResult`, as `(ok, reason)`.
async fn send_file(phone: &mut SessionHandles, file: OutgoingFile) -> (bool, String) {
    let id = file.transfer_id;
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    assert!(sender.send(file));
    let verdict = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult {
                    transfer_id,
                    ok,
                    reason,
                }) if transfer_id == id => return (ok, reason),
                Some(frame) => sender.handle(frame),
                None => panic!("the session ended while waiting for a result"),
            }
        }
    })
    .await;
    verdict.expect("no TransferResult within 20 s")
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_that_fail_locally_leave_the_session_up_and_a_reconnect_works() {
    let h = harness("robust", true).await;
    let (mut phone, outcome) = h.connect().await.unwrap();
    wait_for("the session to register", || h.state.sessions.is_active()).await;
    assert_eq!(
        h.state.snapshot().connected_peer.unwrap().device_name,
        "Test Phone"
    );
    assert_ne!(outcome.udp_key, [0; 32]);

    // 1. Clipboard text the host cannot apply (embedded NUL).
    let bad = ClipboardTextFrame {
        text: "a\0b".into(),
        sensitive: false,
    };
    phone
        .hi
        .send(ControlFrame::ClipboardText(bad))
        .await
        .unwrap();
    wait_for("the clipboard failure to be recorded", || {
        h.state
            .snapshot()
            .recent_activity
            .iter()
            .any(|a| a.summary.contains("Could not copy"))
    })
    .await;
    assert!(h.state.sessions.is_active());

    // 2. A file bigger than the save volume's free space is refused at the offer.
    offer(&phone, 1, "huge.bin", 5 << 40).await;
    assert_eq!(
        next_result(&mut phone).await,
        (false, crate::files::receiver::NO_SPACE.into())
    );
    assert!(h.state.sessions.is_active());

    // 3. Receiving switched off refuses the offer too.
    h.state
        .apply_settings_patch(&SettingsPatch {
            files_receive_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    offer(&phone, 2, "a.txt", 1).await;
    let (ok, reason) = next_result(&mut phone).await;
    assert!(!ok && reason.contains("turned off"), "{reason}");
    h.state
        .apply_settings_patch(&SettingsPatch {
            files_receive_enabled: Some(true),
            ..Default::default()
        })
        .unwrap();

    // 4. The session is still fully working: a real file arrives intact.
    assert_eq!(
        send(
            &mut phone,
            3,
            TransferKind::File,
            "hello.txt",
            b"hello".to_vec()
        )
        .await,
        (true, String::new())
    );
    assert_eq!(
        fs::read(h.downloads().join("Documents/hello.txt")).unwrap(),
        b"hello"
    );
    assert!(h.state.sessions.is_active());

    // 5. Killing the client clears the session at once, and an immediate reconnect succeeds.
    let first_generation = h.state.sessions.current().unwrap().generation;
    drop(phone);
    wait_for("the connected peer to clear", || {
        h.state.snapshot().connected_peer.is_none()
    })
    .await;
    let (_phone_again, _) = h.connect().await.unwrap();
    wait_for("the new session to register", || {
        h.state.sessions.is_active()
    })
    .await;
    assert!(h.state.sessions.current().unwrap().generation > first_generation);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partial_upload_is_kept_for_a_resume_when_the_session_ends() {
    let h = harness("partial", true).await;
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session to register", || h.state.sessions.is_active()).await;

    // More than one piece: only such a file can resume.
    offer(&phone, 1, "big.bin", 5 << 20).await;
    phone
        .bulk
        .send(BulkItem::Chunk {
            transfer_id: 1,
            offset: 0,
            data: vec![7; 4096].into(),
        })
        .await
        .unwrap();
    let area = h.downloads().join(crate::files::receiver::PARTIAL_DIR);
    let part_len = || {
        fs::read_dir(&area).ok().and_then(|d| {
            d.flatten()
                .find(|e| e.path().extension().is_some_and(|x| x == "part"))
                // The handle's size, not the directory entry's, which lags while it is open.
                .and_then(|e| fs::File::open(e.path()).and_then(|f| f.metadata()).ok())
                .map(|m| m.len())
        })
    };
    wait_for("the partial data", || part_len() == Some(4096)).await;

    drop(phone);
    wait_for("the row to say it stopped", || {
        h.state
            .transfer_rows()
            .first()
            .is_some_and(|r| r.state == hub::RowState::Failed)
    })
    .await;
    assert_eq!(part_len(), Some(4096), "the partial stays for a resume");
    assert!(downloads_names(&h).is_empty(), "nothing is published");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_goes_silent_is_dropped_within_seven_seconds() {
    let h = harness("silent", true).await;
    // Completes the handshake, then never reads or writes again: no pings, no pongs.
    let (stream, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let started = Instant::now();
    wait_for("the session to register", || h.state.sessions.is_active()).await;

    let deadline = started + Duration::from_secs(7);
    while h.state.snapshot().connected_peer.is_some() {
        assert!(Instant::now() < deadline, "still connected after 7 s");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "dropped suspiciously early"
    );
    drop(stream);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newest_session_wins_and_the_stale_teardown_leaves_it_alone() {
    let h = harness("latest", true).await;
    let (mut first, _) = h.connect().await.unwrap();
    wait_for("the first session", || h.state.sessions.is_active()).await;
    let first_generation = h.state.sessions.current().unwrap().generation;

    let (_second, _) = h.connect().await.unwrap();
    wait_for("the second session to replace the first", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.generation > first_generation)
    })
    .await;
    tokio::time::timeout(Duration::from_secs(5), first.closed.wait())
        .await
        .expect("the replaced session was not closed");

    // The first session's teardown has run; the second must be untouched.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h
        .state
        .sessions
        .current()
        .is_some_and(|s| s.generation > first_generation));
    assert!(h.state.snapshot().connected_peer.is_some());
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_device_ends_its_live_session_and_locks_it_out() {
    let h = harness("forget", true).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    h.state.remove_peer("phone-1").unwrap();
    let end = tokio::time::timeout(Duration::from_secs(5), phone.closed.wait())
        .await
        .expect("the session survived being forgotten");
    assert!(
        matches!(*end, SessionEnd::PeerEnded),
        "a forgotten device is told, so it does not reconnect: {end:?}"
    );
    wait_for("the peer to clear", || !h.state.sessions.is_active()).await;
    assert!(read_lock(&h.state.trust_store).fingerprints().is_empty());

    let again = tokio::time::timeout(Duration::from_secs(5), h.connect())
        .await
        .expect("reconnect attempt hung");
    assert!(again.is_err(), "a forgotten device must not get a session");
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_is_a_single_slot_that_only_the_current_request_id_can_answer() {
    let h = harness("pairing", false).await;
    h.state.pairing.open_mode();

    let first = DeviceIdentity::generate("phone-1").unwrap();
    let intruder = DeviceIdentity::generate("phone-2").unwrap();

    let first_handshake = {
        let (addr, host_fp, first) = (h.addr, h.state.identity.fingerprint_sha256, first.clone());
        tokio::spawn(async move { connect_as(addr, host_fp, &first, false).await })
    };
    wait_for("the pairing request to appear", || {
        h.state.pairing.pending_view().is_some()
    })
    .await;
    let pending = h.state.pairing.pending_view().unwrap();
    assert_eq!(pending.device_name, "Test Phone");
    assert_eq!(pending.sas_code.len(), 6);

    // A second device asking while one request is pending is refused, not allowed to overwrite it.
    let second = h.connect_raw(&intruder, false).await;
    assert!(second.is_err(), "second pairing must not get a session");
    assert_eq!(
        h.state.pairing.pending_view().unwrap().request_id,
        pending.request_id
    );

    // A stale or invented request id does nothing.
    assert!(!h.state.pairing.respond(pending.request_id + 1, true));
    assert!(h.state.pairing.pending_view().is_some());
    assert!(read_lock(&h.state.trust_store).fingerprints().is_empty());

    // The real one pairs the phone, pins it, closes pairing mode and clears the prompt.
    assert!(h.state.pairing.respond(pending.request_id, true));
    let (_stream, outcome) = first_handshake.await.unwrap().unwrap();
    assert!(outcome.paired_now);
    wait_for("the phone to be pinned", || {
        read_lock(&h.state.trust_store).contains(&first.fingerprint_sha256)
    })
    .await;
    assert!(!h.state.pairing.mode_open());
    assert!(h.state.pairing.pending_view().is_none());
    assert!(!read_lock(&h.state.trust_store).contains(&intruder.fingerprint_sha256));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rejected_pairing_pins_nothing_and_frees_the_slot() {
    let h = harness("rejected", false).await;
    h.state.pairing.open_mode();
    let attempt = {
        let (addr, host_fp, phone) = (h.addr, h.state.identity.fingerprint_sha256, h.phone.clone());
        tokio::spawn(async move { connect_as(addr, host_fp, &phone, false).await })
    };
    wait_for("the request", || h.state.pairing.pending_view().is_some()).await;
    let id = h.state.pairing.pending_view().unwrap().request_id;
    assert!(h.state.pairing.respond(id, false));
    assert!(attempt.await.unwrap().is_err());
    wait_for("the slot to clear", || {
        h.state.pairing.pending_view().is_none()
    })
    .await;
    assert!(read_lock(&h.state.trust_store).fingerprints().is_empty());
    wait_for("the pairing window to close", || {
        !h.state.pairing.mode_open()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn one_address_cannot_hold_more_than_two_handshake_slots() {
    use tokio::io::AsyncReadExt;

    let h = harness("cap", true).await;
    // Two connections that start no TLS handshake occupy this address's two slots.
    let mut stalled = Vec::new();
    for _ in 0..2 {
        stalled.push(tokio::net::TcpStream::connect(h.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut extra = tokio::net::TcpStream::connect(h.addr).await.unwrap();
    let mut byte = [0u8; 1];
    let verdict = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut byte))
        .await
        .expect("the extra connection was not closed");
    assert!(matches!(verdict, Ok(0) | Err(_)), "{verdict:?}");
    wait_for("the refusal to be reported", || {
        h.state
            .snapshot()
            .recent_activity
            .iter()
            .any(|a| a.summary.starts_with("Too many connection attempts"))
    })
    .await;

    // The two in the handshake were not disturbed.
    let first = tokio::time::timeout(Duration::from_millis(300), stalled[0].read(&mut byte)).await;
    assert!(
        first.is_err(),
        "a connection inside its handshake was closed"
    );

    // Once a slot frees up, a real phone gets in.
    drop(stalled);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (_phone, _) = h.connect().await.unwrap();
}

#[tokio::test]
async fn the_tls_config_is_rebuilt_only_when_trust_or_pairing_mode_changes() {
    let dir = TempDir::new("tls");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let a = state.server_config().unwrap();
    assert!(Arc::ptr_eq(&a, &state.server_config().unwrap()));

    state.pairing.open_mode();
    let b = state.server_config().unwrap();
    assert!(!Arc::ptr_eq(&a, &b));
    assert!(Arc::ptr_eq(&b, &state.server_config().unwrap()));

    state.pairing.close_mode();
    let c = state.server_config().unwrap();
    assert!(!Arc::ptr_eq(&b, &c));

    state.pin_peer("p".into(), "P".into(), [3; 32]).unwrap();
    let d = state.server_config().unwrap();
    assert!(!Arc::ptr_eq(&c, &d));
    assert!(Arc::ptr_eq(&d, &state.server_config().unwrap()));
}

#[tokio::test]
async fn an_invalid_settings_patch_changes_nothing() {
    let dir = TempDir::new("settings");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let before = fs::read_to_string(&state.config_path).unwrap();

    for bad in [
        SettingsPatch {
            pointer_sensitivity: Some(9.0),
            remote_input_enabled: Some(false),
            ..Default::default()
        },
        SettingsPatch {
            log_level: Some("shout".into()),
            ..Default::default()
        },
    ] {
        assert!(state.apply_settings_patch(&bad).is_err());
    }
    assert_eq!(fs::read_to_string(&state.config_path).unwrap(), before);
    assert!(state.input.enabled());
    assert!(state.config_snapshot().input.remote_input_enabled);

    state
        .apply_settings_patch(&SettingsPatch {
            remote_input_enabled: Some(false),
            pointer_sensitivity: Some(2.0),
            files_receive_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!state.input.enabled());
    assert!(!state.files_receive_enabled.load(Ordering::Relaxed));
    let saved = store::load_or_create(&state.config_path).unwrap();
    assert!(!saved.input.remote_input_enabled);
    assert_eq!(saved.input.pointer_sensitivity, 2.0);
}

#[test]
fn the_old_roaming_folder_is_moved_once_and_never_over_an_existing_one() {
    let dir = TempDir::new("migrate");
    let old = dir.0.join("Roaming").join("Synk");
    let new = dir.0.join("Local").join("Synk");
    fs::create_dir_all(old.join("identity")).unwrap();
    fs::write(old.join("config.toml"), "x").unwrap();
    fs::write(old.join("identity").join("device.key.der"), "k").unwrap();

    migrate_legacy_dir(&old, &new).unwrap();
    assert!(!old.exists());
    assert_eq!(fs::read_to_string(new.join("config.toml")).unwrap(), "x");
    assert!(new.join("identity").join("device.key.der").exists());

    // A second run, or a folder that already exists, is left alone.
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("config.toml"), "other").unwrap();
    migrate_legacy_dir(&old, &new).unwrap();
    assert_eq!(fs::read_to_string(new.join("config.toml")).unwrap(), "x");
    assert!(old.exists());
    migrate_legacy_dir(&dir.0.join("nothing"), &dir.0.join("elsewhere")).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_daemon_binds_its_ports_carries_input_end_to_end_and_stops_cleanly() {
    let dir = TempDir::new("lifecycle");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let phone = DeviceIdentity::generate("phone-1").unwrap();
    state
        .pin_peer(
            "phone-1".into(),
            "Test Phone".into(),
            phone.fingerprint_sha256,
        )
        .unwrap();
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let desktop = RecordingSink::default();
    // A partial download an earlier run left behind is cleaned up when the daemon starts.
    let stale = dir.0.join("downloads").join(".synk-0123456789abcdef.part");
    fs::create_dir_all(dir.0.join("downloads")).unwrap();
    fs::write(&stale, b"half a file").unwrap();
    let started = start(
        Arc::clone(&state),
        Listen {
            control: loopback(0),
            input: loopback(0),
            discovery_port: None,
        },
        isolated(&desktop),
    )
    .await
    .expect("the daemon starts");
    let (input_addr, input_thread) = started.input.expect("the input socket binds");
    assert!(started.control_addr.port() != 0 && input_addr.port() != 0);
    assert!(
        !stale.exists(),
        "the stale partial file was not removed at start"
    );

    // A phone pairs-free (already pinned), gets a session and its UDP key opens datagrams.
    let (_stream, outcome) = connect_as(
        started.control_addr,
        state.identity.fingerprint_sha256,
        &phone,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        outcome.peer_udp_port,
        input_addr.port(),
        "Hello must carry the port the input socket is really bound to"
    );
    wait_for("the session", || state.sessions.is_active()).await;
    let sender = UdpInputSender::connect(input_addr, &outcome.udp_key).unwrap();
    for _ in 0..3 {
        // Real motion is safe here: the recording sink stands in for the desktop.
        sender
            .send(&InputState {
                dx: 8,
                ..InputState::default()
            })
            .unwrap();
    }
    wait_for("the input packets", || {
        state
            .snapshot()
            .connected_peer
            .is_some_and(|p| p.udp_packets_received == 3)
    })
    .await;

    wait_for(
        "the motion to reach the recording sink, not SendInput",
        || desktop.0.load(Ordering::Relaxed) > 0,
    )
    .await;

    state.shutdown();
    input_thread
        .join()
        .expect("the input thread exits when stopped");
    wait_for("the session to end", || !state.sessions.is_active()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_device_knocking_repeatedly_adds_one_rejection_notice() {
    let h = harness("knock", true).await;
    let intruder = DeviceIdentity::generate("intruder").unwrap();
    let rejected = |state: &DaemonState| {
        state
            .snapshot()
            .recent_activity
            .iter()
            .filter(|a| a.summary == "Rejected an untrusted device")
            .count()
    };

    for _ in 0..4 {
        assert!(h.connect_raw(&intruder, false).await.is_err());
    }
    wait_for("the rejection notice", || rejected(&h.state) == 1).await;
    // Let any further handshake failures be reported before counting again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rejected(&h.state), 1);
}

#[test]
fn notices_come_at_most_once_per_window_for_each_kind() {
    let dir = TempDir::new("notice");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    assert!(state.notice_due(Notice::UntrustedDevice));
    assert!(!state.notice_due(Notice::UntrustedDevice));
    assert!(
        state.notice_due(Notice::PairingFailed),
        "another kind has its own clock"
    );
    lock(&state.notices)[Notice::UntrustedDevice as usize] =
        Instant::now().checked_sub(Duration::from_secs(11));
    assert!(state.notice_due(Notice::UntrustedDevice));
}

#[test]
fn transfer_ids_start_at_a_random_nonzero_value_and_count_up() {
    let dir = TempDir::new("ids");
    let a = DaemonState::with_dirs(dir.0.join("a"), dir.0.join("downloads")).unwrap();
    let b = DaemonState::with_dirs(dir.0.join("b"), dir.0.join("downloads")).unwrap();
    let first = a.next_transfer_id();
    assert_ne!(first, 0);
    assert_eq!(a.next_transfer_id(), first.wrapping_add(1));
    assert_ne!(
        first,
        b.next_transfer_id(),
        "two hosts must not share a start"
    );
}

/// A phone that answers the host's clipboard-image offer with `refusal` stops the host from
/// sending the rest of the image.
async fn refused_image_stops_chunks(tag: &str, refusal: impl Fn(u64) -> ControlFrame) {
    // 2048 chunks, far more than the lanes and socket buffers can hold ahead of a stalled reader.
    const IMAGE_BYTES: usize = 32 << 20;
    const CHUNKS: usize = IMAGE_BYTES.div_ceil(synk_core::protocol::TRANSFER_CHUNK_BYTES);

    let h = harness(tag, true).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    h.state
        .sessions
        .current()
        .unwrap()
        .images
        .offer(vec![0; IMAGE_BYTES]);

    let id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferOffer { transfer_id, .. }) => return transfer_id,
                Some(_) => {}
                None => panic!("the session ended before the offer arrived"),
            }
        }
    })
    .await
    .expect("no TransferOffer within 5 s");
    phone.hi.send(refusal(id)).await.unwrap();
    // Not reading yet: whatever the host still pushes piles up behind the lanes and sockets.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let mut chunks = 0usize;
    while let Ok(Some(frame)) =
        tokio::time::timeout(Duration::from_millis(500), phone.incoming.recv()).await
    {
        if matches!(frame, ControlFrame::TransferChunk { .. }) {
            chunks += 1;
        }
    }
    assert!(
        chunks < CHUNKS / 2,
        "the host sent {chunks} of {CHUNKS} chunks after the phone refused the image"
    );
    assert!(h.state.sessions.is_active());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_the_phone_declines_with_a_result_stops_being_sent() {
    refused_image_stops_chunks("decline", |id| {
        ControlFrame::transfer_result(id, false, "no thanks")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_the_phone_cancels_stops_being_sent() {
    refused_image_stops_chunks("cancel", |transfer_id| ControlFrame::TransferStop {
        transfer_id,
        keep_partial: false,
    })
    .await;
}

fn count_activity(state: &DaemonState, summary: &str) -> usize {
    state
        .snapshot()
        .recent_activity
        .iter()
        .filter(|a| a.summary == summary)
        .count()
}

/// A phone that starts pairing and walks away after reading the host's nonce: it has seen the
/// code, and now it quits without showing itself to the user.
async fn abandon_pairing(h: &Harness) {
    let config = build_client_config(&h.phone, PeerTrustMode::PairingOnly).unwrap();
    let mut stream = connect_mtls(h.addr, config).await.unwrap();
    stream
        .send(&ControlFrame::Hello {
            device_id: "phone-1".into(),
            device_name: "Test Phone".into(),
            udp_port: 0,
            knows_peer: false,
        })
        .await
        .unwrap();
    assert!(matches!(
        stream.recv().await.unwrap(),
        ControlFrame::Hello { .. }
    ));
    stream
        .send(&ControlFrame::PairCommit {
            commitment: [7; 32],
        })
        .await
        .unwrap();
    assert!(matches!(
        stream.recv().await.unwrap(),
        ControlFrame::PairNonce { .. }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_pairing_attempt_closes_pairing_mode() {
    let h = harness("abandon", false).await;
    h.state.pairing.open_mode();

    abandon_pairing(&h).await;
    wait_for("pairing mode to close", || !h.state.pairing.mode_open()).await;
    wait_for("the pairing report", || {
        count_activity(&h.state, "Pairing cancelled or failed") == 1
    })
    .await;
    assert!(read_lock(&h.state.trust_store).fingerprints().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_failed_pairings_gives_one_entry_and_a_burst_of_strangers_one_more() {
    let h = harness("burst", true).await;
    let stranger = DeviceIdentity::generate("stranger").unwrap();
    for _ in 0..5 {
        h.state.pairing.open_mode();
        abandon_pairing(&h).await;
        wait_for("pairing mode to close", || !h.state.pairing.mode_open()).await;
        assert!(h.connect_raw(&stranger, false).await.is_err());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count_activity(&h.state, "Pairing cancelled or failed"), 1);
    assert_eq!(count_activity(&h.state, "Rejected an untrusted device"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn turning_pairing_mode_off_cancels_the_prompt_on_screen() {
    let h = harness("mode-off", false).await;
    h.state.pairing.open_mode();
    let attempt = {
        let (addr, host_fp, phone) = (h.addr, h.state.identity.fingerprint_sha256, h.phone.clone());
        tokio::spawn(async move { connect_as(addr, host_fp, &phone, false).await })
    };
    wait_for("the request", || h.state.pairing.pending_view().is_some()).await;

    h.state.set_pairing_mode(false);
    assert!(h.state.pairing.pending_view().is_none());
    assert!(!h.state.pairing.mode_open());
    let ended = tokio::time::timeout(Duration::from_secs(5), attempt)
        .await
        .expect("the phone was not told")
        .unwrap();
    assert!(ended.is_err(), "the pairing must not complete");
    assert!(read_lock(&h.state.trust_store).fingerprints().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_different_device_replacing_a_session_ends_the_old_one_in_an_orderly_way() {
    let h = harness("evict", true).await;
    let tablet = DeviceIdentity::generate("tablet-1").unwrap();
    h.state
        .pin_peer(
            "tablet-1".into(),
            "Tablet".into(),
            tablet.fingerprint_sha256,
        )
        .unwrap();

    let (mut first, _) = h.connect().await.unwrap();
    wait_for("the first session", || h.state.sessions.is_active()).await;
    let first_generation = h.state.sessions.current().unwrap().generation;
    let (stream, _) = h.connect_raw(&tablet, true).await.unwrap();
    let (reader, writer) = stream.into_split();
    let _second = Session::start(reader, writer);
    wait_for("the tablet to take over", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.generation > first_generation)
    })
    .await;

    let end = tokio::time::timeout(Duration::from_secs(5), first.closed.wait())
        .await
        .expect("the replaced session was not closed");
    assert!(
        matches!(*end, SessionEnd::PeerEnded),
        "the phone must see the PC end the session, not a dropped connection: {end:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_device_replacing_its_session_is_not_told_the_pc_ended_it() {
    let h = harness("same-device", true).await;
    let (mut first, _) = h.connect().await.unwrap();
    wait_for("the first session", || h.state.sessions.is_active()).await;
    let first_generation = h.state.sessions.current().unwrap().generation;
    let (second, _) = h.connect().await.unwrap();
    wait_for("the second session", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.generation > first_generation)
    })
    .await;

    let end = tokio::time::timeout(Duration::from_secs(5), first.closed.wait())
        .await
        .expect("the replaced session was not closed");
    assert!(
        !matches!(*end, SessionEnd::PeerEnded),
        "a phone that reconnects must reconnect again if this ends: {end:?}"
    );

    // The replaced session's teardown must not read "Disconnected" after the replacement's "Connected".
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(count_activity(&h.state, "Disconnected from Test Phone"), 0);
    assert_eq!(
        h.state.snapshot().recent_activity[0].summary,
        "Connected to Test Phone"
    );

    drop(second);
    wait_for("the disconnect entry", || {
        count_activity(&h.state, "Disconnected from Test Phone") == 1
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_taken_input_port_is_reported_and_control_connections_are_refused_before_tls() {
    use tokio::io::AsyncReadExt;

    let dir = TempDir::new("no-input");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let phone = DeviceIdentity::generate("phone-1").unwrap();
    state
        .pin_peer(
            "phone-1".into(),
            "Test Phone".into(),
            phone.fingerprint_sha256,
        )
        .unwrap();
    let taken = UdpSocket::bind("127.0.0.1:0").unwrap();
    let taken_port = taken.local_addr().unwrap().port();
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let started = start(
        Arc::clone(&state),
        Listen {
            control: loopback(0),
            input: loopback(taken_port),
            discovery_port: None,
        },
        isolated(&RecordingSink::default()),
    )
    .await
    .expect("the daemon still starts");
    assert!(started.input.is_none());
    assert_eq!(state.input.port(), 0);

    let message = state
        .snapshot()
        .listen_error
        .expect("the failure is visible");
    assert!(message.contains(&taken_port.to_string()), "{message}");
    assert_eq!(
        state
            .snapshot()
            .recent_activity
            .iter()
            .filter(|a| a.summary.contains(&taken_port.to_string()))
            .count(),
        1
    );

    // The connection is closed before any TLS: no bytes are exchanged and nothing is registered.
    let mut raw = tokio::net::TcpStream::connect(started.control_addr)
        .await
        .unwrap();
    let mut byte = [0u8; 1];
    let verdict = tokio::time::timeout(Duration::from_secs(2), raw.read(&mut byte))
        .await
        .expect("the connection was not closed");
    assert!(matches!(verdict, Ok(0) | Err(_)), "{verdict:?}");
    let attempt = tokio::time::timeout(
        Duration::from_secs(5),
        connect_as(
            started.control_addr,
            state.identity.fingerprint_sha256,
            &phone,
            true,
        ),
    )
    .await
    .expect("the connection attempt hung");
    assert!(attempt.is_err());
    assert!(!state.sessions.is_active());
    assert_eq!(count_activity(&state, "Connected to Test Phone"), 0);
}

#[test]
fn a_config_reset_and_a_folder_move_during_startup_are_in_the_log_file() {
    let dir = TempDir::new("startup-log");
    let roaming = dir.0.join("roaming").join("Synk");
    fs::create_dir_all(&roaming).unwrap();
    fs::write(roaming.join("config.toml"), "this is [not valid toml").unwrap();
    let dirs = Dirs {
        data: dir.0.join("local").join("Synk"),
        legacy_data: Some(roaming),
        save_root: dir.0.join("downloads"),
        send_to: None,
    };

    // The same order as `main`: move the folder, start logging, report the move, load the state.
    let moved = dirs.migrate_legacy();
    let writer = RotatingFileWriter::new(dirs.log_file());
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(writer)
        .finish();
    let state = tracing::subscriber::with_default(subscriber, || {
        moved.log();
        DaemonState::with_dirs(dirs.data.clone(), dirs.save_root.clone())
    })
    .expect("the damaged config is replaced, not fatal");

    let log = fs::read_to_string(dirs.log_file()).unwrap();
    assert!(log.contains("moved the Synk data folder"), "{log}");
    assert!(log.contains("is unusable"), "{log}");
    assert!(dirs.data.join("config.toml.corrupt").exists());
    assert_ne!(state.config_snapshot().device.id, "");
}

#[test]
fn the_downloads_folder_is_never_the_working_directory() {
    let known = PathBuf::from(r"D:\Relocated\Downloads");
    assert_eq!(
        downloads_dir(Some(known.clone()), None).unwrap(),
        known.join("Synk")
    );
    assert_eq!(
        downloads_dir(None, Some(r"C:\Users\Someone".into())).unwrap(),
        PathBuf::from(r"C:\Users\Someone\Downloads\Synk")
    );
    assert!(downloads_dir(None, None).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connected_phone_gets_fresh_figures_pushed_every_couple_of_seconds() {
    let dir = TempDir::new("telemetry");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let phone = DeviceIdentity::generate("phone-1").unwrap();
    state
        .pin_peer(
            "phone-1".into(),
            "Test Phone".into(),
            phone.fingerprint_sha256,
        )
        .unwrap();
    let loopback = |port| SocketAddr::from(([127, 0, 0, 1], port));
    let started = start(
        Arc::clone(&state),
        Listen {
            control: loopback(0),
            input: loopback(0),
            discovery_port: None,
        },
        isolated(&RecordingSink::default()),
    )
    .await
    .unwrap();
    let (input_addr, input_thread) = started.input.unwrap();
    let (stream, outcome) = connect_as(
        started.control_addr,
        state.identity.fingerprint_sha256,
        &phone,
        true,
    )
    .await
    .unwrap();
    let (reader, writer) = stream.into_split();
    let _phone_session = Session::start(reader, writer);
    wait_for("the session", || state.sessions.is_active()).await;

    let sender = UdpInputSender::connect(input_addr, &outcome.udp_key).unwrap();
    let send = |count: u64| {
        for _ in 0..count {
            sender
                .send(&InputState {
                    dx: 8,
                    ..InputState::default()
                })
                .unwrap();
        }
    };
    send(3);
    wait_for("the first packets", || state.input.packets() == 3).await;
    let first = state.snapshot().connected_peer.unwrap();
    let refreshes = state.ui_refreshes.load(Ordering::Relaxed);

    send(4);
    let deadline = Instant::now() + Duration::from_secs(8);
    while state.ui_refreshes.load(Ordering::Relaxed) < refreshes + 2 {
        assert!(Instant::now() < deadline, "the UI was not refreshed twice");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let later = state.snapshot().connected_peer.unwrap();
    assert!(later.udp_packets_received > first.udp_packets_received);
    assert!(
        later.last_rtt_us > 0,
        "the first Pong should have set the RTT"
    );

    state.shutdown();
    input_thread.join().unwrap();
}

/// Lets the slow image step go when the test ends, however it ends.
struct ReleaseOnDrop(Arc<AtomicBool>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A clipboard whose image step takes as long as the test lets it.
struct SlowImages {
    started: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl ClipboardWriter for SlowImages {
    fn write_text(&self, _text: &str, _sensitive: bool, _auto_clear_secs: u32) -> SynkResult<()> {
        Ok(())
    }

    fn write_image(&self, _raw: &[u8], _max_bytes: usize) -> SynkResult<usize> {
        self.started.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(1)
    }
}

fn tiny_png() -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbaImage::new(2, 2)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
        .unwrap();
    out
}

async fn send_image(phone: &mut SessionHandles, id: u64, bytes: Vec<u8>) -> (bool, String) {
    send(
        phone,
        id,
        TransferKind::ClipboardImage,
        "clipboard.png",
        bytes,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn keystrokes_are_not_held_up_by_a_slow_image_step() {
    let desktop = RecordingSink::default();
    let (started, release) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let mut services = isolated(&desktop);
    services.clipboard = Arc::new(SlowImages {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });
    let _release = ReleaseOnDrop(Arc::clone(&release));
    let h = harness_with("slow-image", true, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    // The image is complete and its (slow) step is running...
    assert!(send_image(&mut phone, 1, tiny_png()).await.0);
    wait_for("the image step to start", || started.load(Ordering::SeqCst)).await;
    // ...while more than the worker's queue holds streams in behind it...
    let big = vec![1u8; 12 << 20];
    assert_eq!(
        send(&mut phone, 2, TransferKind::File, "big.bin", big).await,
        (true, String::new()),
        "the transfer behind the slow image step stalled"
    );
    // ...and the user types.
    for _ in 0..3 {
        phone
            .hi
            .send(ControlFrame::KeyEvent(KeyEventFrame {
                text: "a".into(),
                virtual_key: 0,
                is_down: true,
            }))
            .await
            .unwrap();
    }
    wait_for("the keystrokes to be injected", || {
        desktop.0.load(Ordering::Relaxed) >= 6
    })
    .await;
    assert!(
        !release.load(Ordering::SeqCst),
        "the keys must not have waited for the image"
    );
}

/// A notifier that remembers what it was told.
#[derive(Default)]
struct Told(StdMutex<Vec<Received>>);

impl Notifier for Told {
    fn received(&self, what: Received) {
        lock(&self.0).push(what);
    }

    fn say(&self, _text: &str) {}
}

/// Every file under `root` (outside the partial area), as `/`-separated paths, sorted.
fn files_under(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let mut pending = vec![(root.to_owned(), String::new())];
    while let Some((dir, prefix)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == crate::files::receiver::PARTIAL_DIR {
                continue;
            }
            if entry.file_type().unwrap().is_dir() {
                pending.push((entry.path(), format!("{prefix}{name}/")));
            } else {
                names.push(format!("{prefix}{name}"));
            }
        }
    }
    names.sort();
    names
}

fn downloads_names(h: &Harness) -> Vec<String> {
    files_under(&h.downloads())
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_the_clipboard_cannot_take_is_saved_as_a_file_and_the_phone_hears_ok() {
    let clipboard = Arc::new(SanitizeOnly::default());
    let told = Arc::new(Told::default());
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = clipboard.clone();
    services.notifier = told.clone();
    let h = harness_with("heic", true, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    // An image the clipboard handles goes on the clipboard and is announced.
    assert_eq!(
        send_image(&mut phone, 1, tiny_png()).await,
        (true, String::new())
    );
    wait_for("the image on the clipboard", || {
        !lock(&clipboard.images).is_empty()
    })
    .await;
    assert_eq!(downloads_names(&h).len(), 0);

    // HEIC bytes cannot: they are kept as a file named after what they are.
    let heic = [
        &[0, 0, 0, 24, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'c'][..],
        &[0; 32],
    ]
    .concat();
    assert_eq!(
        send_image(&mut phone, 2, heic.clone()).await,
        (true, String::new())
    );
    wait_for("the saved image", || {
        downloads_names(&h) == ["Pictures/clipboard-image.heic"]
    })
    .await;
    assert_eq!(
        fs::read(h.downloads().join("Pictures/clipboard-image.heic")).unwrap(),
        heic
    );
    wait_for("the activity entry", || {
        h.state
            .snapshot()
            .recent_activity
            .iter()
            .any(|a| a.summary.contains("cannot take this image"))
    })
    .await;
    wait_for("both notifications", || lock(&told.0).len() == 2).await;
    assert_eq!(*lock(&told.0), [Received::Image, Received::Image]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_over_the_clipboard_limit_but_within_the_file_limit_is_received_as_a_file() {
    let clipboard = Arc::new(SanitizeOnly::default());
    let told = Arc::new(Told::default());
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = clipboard.clone();
    services.notifier = told.clone();
    let h = harness_with("big-image", true, services).await;
    write_lock(&h.state.config).clipboard.max_image_mb = 1;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    let big = vec![5u8; 2 << 20];
    assert_eq!(
        send_image(&mut phone, 1, big.clone()).await,
        (true, String::new())
    );
    wait_for("the saved image", || {
        downloads_names(&h) == ["Pictures/clipboard.png"]
    })
    .await;
    assert_eq!(
        fs::read(h.downloads().join("Pictures/clipboard.png")).unwrap(),
        big
    );
    assert!(lock(&clipboard.images).is_empty());
    wait_for("the notification", || !lock(&told.0).is_empty()).await;
    assert_eq!(*lock(&told.0), [Received::Image]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_received_file_is_announced_with_a_notification() {
    let told = Arc::new(Told::default());
    let mut services = isolated(&RecordingSink::default());
    services.notifier = told.clone();
    let h = harness_with("file-notice", true, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    assert_eq!(
        send(&mut phone, 1, TransferKind::File, "a.txt", b"hi".to_vec()).await,
        (true, String::new())
    );
    wait_for("the notification", || !lock(&told.0).is_empty()).await;
    assert_eq!(*lock(&told.0), [Received::File]);
}

#[tokio::test(flavor = "multi_thread")]
async fn newer_clipboard_text_cancels_the_older_image_that_is_still_being_sent() {
    let h = harness("supersede", true).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let session = h.state.sessions.current().unwrap();
    session.images.offer(vec![0; 8 << 20]);

    let id = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferOffer { transfer_id, .. }) => return transfer_id,
                Some(_) => {}
                None => panic!("the session ended before the offer arrived"),
            }
        }
    })
    .await
    .expect("no TransferOffer within 5 s");

    // The phone is not reading, so the image is still in flight when the text is copied.
    let text = LocalClipboardItem::Text {
        text: "newer".into(),
        sensitive: false,
    };
    let forwarding = tokio::spawn({
        let session = Arc::clone(&session);
        async move { forward_item(&session, text).await }
    });

    let mut seen = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(frame) = phone.incoming.recv().await {
            let is_text = matches!(frame, ControlFrame::ClipboardText(_));
            seen.push(frame);
            if is_text {
                break;
            }
        }
    })
    .await
    .expect("the text never arrived");
    forwarding.await.unwrap();

    let position = |wanted: &dyn Fn(&ControlFrame) -> bool| seen.iter().position(wanted);
    let cancel = position(
        &|f| matches!(f, ControlFrame::TransferStop { transfer_id, .. } if *transfer_id == id),
    );
    let text_at = position(&|f| matches!(f, ControlFrame::ClipboardText(_)));
    assert!(cancel.is_some(), "the image was not cancelled");
    assert!(cancel < text_at, "the cancel must come before the text");
    assert!(
        position(&|f| matches!(f, ControlFrame::TransferComplete { .. })).is_none(),
        "the older image must never complete"
    );
    // Nothing of the image completes after the text either.
    while let Ok(Some(frame)) =
        tokio::time::timeout(Duration::from_millis(500), phone.incoming.recv()).await
    {
        assert!(!matches!(frame, ControlFrame::TransferComplete { .. }));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_superseded_image_never_has_frames_behind_its_cancel_or_the_newer_text() {
    let h = harness("supersede-race", true).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let session = h.state.sessions.current().unwrap();

    // The phone reads slowly, so the bulk lane is often full when the next copy arrives.
    let reader = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Ok(Some(frame)) =
            tokio::time::timeout(Duration::from_secs(2), phone.incoming.recv()).await
        {
            seen.push(frame);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        seen
    });
    for round in 0..40u8 {
        // An image, and a newer text copied right behind it, before its sender has started.
        session.images.offer(vec![round; 40_000]);
        // Anywhere from "before the sender has looked" to "the image is on the wire".
        tokio::time::sleep(Duration::from_micros(u64::from(round % 5) * 400)).await;
        let text = LocalClipboardItem::Text {
            text: format!("t{round}"),
            sensitive: false,
        };
        tokio::time::timeout(Duration::from_secs(10), forward_item(&session, text))
            .await
            .expect("forwarding the text stalled");
    }
    let seen = reader.await.unwrap();
    let trace: Vec<String> = seen
        .iter()
        .map(|f| match f {
            ControlFrame::TransferOffer { transfer_id, .. } => {
                format!("offer{}", transfer_id % 1000)
            }
            ControlFrame::TransferChunk { .. } => "c".into(),
            ControlFrame::TransferComplete { transfer_id, .. } => {
                format!("done{}", transfer_id % 1000)
            }
            ControlFrame::TransferStop { transfer_id, .. } => format!("stop{}", transfer_id % 1000),
            ControlFrame::ClipboardText(t) => t.text.clone(),
            other => other.kind_name().to_owned(),
        })
        .collect();
    let trace = trace.join(" ");

    let at = |wanted: &dyn Fn(&ControlFrame) -> bool| -> Vec<usize> {
        (0..seen.len()).filter(|&i| wanted(&seen[i])).collect()
    };
    // The newest text is always last: the phone sees the texts in the order they were copied.
    let texts: Vec<usize> = seen
        .iter()
        .filter_map(|f| match f {
            ControlFrame::ClipboardText(t) => t.text[1..].parse().ok(),
            _ => None,
        })
        .collect();
    assert_eq!(texts, (0..40).collect::<Vec<usize>>(), "{trace}");

    let offers = at(&|f| matches!(f, ControlFrame::TransferOffer { .. }));
    assert!(!offers.is_empty(), "no image was ever offered");
    for &offer in &offers {
        let ControlFrame::TransferOffer {
            transfer_id: id, ..
        } = seen[offer]
        else {
            unreachable!()
        };
        let ends: Vec<usize> = at(&|f| {
            matches!(f, ControlFrame::TransferComplete { transfer_id, .. }
                | ControlFrame::TransferStop { transfer_id, .. } if *transfer_id == id)
        });
        let first_end = ends.first().copied();
        assert!(
            first_end.is_some_and(|end| end > offer),
            "transfer {id} was offered and never completed or cancelled in order: {trace}"
        );
        // Whatever the image's fate, it is over before the next text goes out.
        let next_text = at(&|f| matches!(f, ControlFrame::ClipboardText(_)))
            .into_iter()
            .find(|&t| t > offer);
        assert!(
            next_text.is_none_or(|t| first_end.is_some_and(|end| end < t)),
            "the text overtook image {id}: {trace}"
        );
        assert!(
            ends.iter().all(|&end| end > offer),
            "a frame of image {id} is behind its end"
        );
    }
    // No frame of an image follows its cancel.
    for cancel in at(&|f| matches!(f, ControlFrame::TransferStop { .. })) {
        let ControlFrame::TransferStop {
            transfer_id: id, ..
        } = seen[cancel]
        else {
            unreachable!()
        };
        assert!(
            !seen[cancel + 1..].iter().any(|f| matches!(f,
                ControlFrame::TransferOffer { transfer_id, .. }
                | ControlFrame::TransferChunk { transfer_id, .. }
                | ControlFrame::TransferComplete { transfer_id, .. } if *transfer_id == id)),
            "image {id} has frames behind its cancel"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_untrusted_handshake_gets_no_nonce_while_one_is_running() {
    let h = harness("one-guess", false).await;
    h.state.pairing.open_mode();
    let config =
        |phone: &DeviceIdentity| build_client_config(phone, PeerTrustMode::PairingOnly).unwrap();
    let hello = ControlFrame::Hello {
        device_id: "phone-1".into(),
        device_name: "Test Phone".into(),
        udp_port: 0,
        knows_peer: false,
    };

    // The first attacker connection reads the nonce and keeps the handshake open.
    let mut first = connect_mtls(h.addr, config(&h.phone)).await.unwrap();
    first.send(&hello).await.unwrap();
    assert!(matches!(
        first.recv().await.unwrap(),
        ControlFrame::Hello { .. }
    ));
    first
        .send(&ControlFrame::PairCommit {
            commitment: [7; 32],
        })
        .await
        .unwrap();
    assert!(matches!(
        first.recv().await.unwrap(),
        ControlFrame::PairNonce { .. }
    ));

    // A second one never gets as far as a Hello answer, let alone a nonce.
    let other = DeviceIdentity::generate("other").unwrap();
    let mut second = connect_mtls(h.addr, config(&other)).await.unwrap();
    let _ = second.send(&hello).await;
    let answer = tokio::time::timeout(Duration::from_secs(5), second.recv())
        .await
        .expect("the second connection was left hanging");
    assert!(answer.is_err(), "got {answer:?}");
}

struct FlakyClipboard {
    failures_left: StdMutex<u32>,
}

impl ClipboardWriter for FlakyClipboard {
    fn write_text(&self, _text: &str, _sensitive: bool, _auto_clear_secs: u32) -> SynkResult<()> {
        Ok(())
    }

    fn write_image(&self, _raw: &[u8], _max_bytes: usize) -> SynkResult<usize> {
        let mut left = lock(&self.failures_left);
        if *left > 0 {
            *left -= 1;
            return Err(SynkError::Transport("the clipboard is busy".into()));
        }
        drop(left);
        Ok(1)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_clipboard_is_retried_before_an_image_is_saved_as_a_file() {
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = Arc::new(FlakyClipboard {
        failures_left: StdMutex::new(2),
    });
    let h = harness_with("busy", true, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    assert_eq!(
        send_image(&mut phone, 1, tiny_png()).await,
        (true, String::new())
    );
    wait_for("the image on the clipboard", || {
        count_activity(&h.state, "Image copied to clipboard (0 KB)") == 1
    })
    .await;
    assert!(
        downloads_names(&h).is_empty(),
        "two busy tries are not a failure"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_that_cannot_be_kept_says_why_when_file_receiving_is_off() {
    let h = harness("files-off", true).await;
    h.state
        .apply_settings_patch(&SettingsPatch {
            files_receive_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    let heic = [
        &[0, 0, 0, 24, b'f', b't', b'y', b'p', b'h', b'e', b'i', b'c'][..],
        &[0; 32],
    ]
    .concat();
    assert_eq!(send_image(&mut phone, 1, heic).await, (true, String::new()));
    wait_for("the failure entry", || {
        h.state
            .snapshot()
            .recent_activity
            .iter()
            .any(|a| a.kind == "error" && a.summary.contains("file receiving is off"))
    })
    .await;
    assert_eq!(downloads_names(&h).len(), 0);
}

mod delete;
mod files;
