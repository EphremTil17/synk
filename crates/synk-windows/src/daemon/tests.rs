//! The daemon against a real phone-side client from `synk-core`, over loopback mTLS.

use std::collections::HashSet;
use std::future::Future;
use std::io::Cursor;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::pin::Pin;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use synk_core::crypto::{build_client_config, random_bytes, PeerTrustMode};
use synk_core::host_input::InputSink;
use synk_core::logging::file_sink::RotatingFileWriter;
use synk_core::protocol::{
    ClipboardTextFrame, ControlFrame, InputState, KeyEventFrame, TransferKind,
    FEATURE_USER_INITIATED,
};
use synk_core::session::{
    handshake, BulkItem, HandshakeOutcome, LocalInfo, PairingPrompt, Role, Session, SessionEnd,
    SessionHandles,
};
use synk_core::transfer::{OutgoingFile, TransferSender};
use synk_core::transport::{connect_mtls, MtlsPeerStream, UdpInputSender};
use tokio::net::TcpListener;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

use super::server::{self, forward_item, serve, start, Listen, Services};
use super::transfers::{ClipboardWriter, SanitizeOnly};
use super::*;
use crate::clipboard::LocalClipboardItem;
use crate::firewall::Elevated;
use crate::helper::link::tests::Fake;
use crate::notify::{Note, Notifier};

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
        features: 0,
    }
}

/// Connect `phone` to the daemon at `addr` and run the phone side of the handshake.
async fn connect_as(
    addr: SocketAddr,
    host_fp: [u8; 32],
    phone: &DeviceIdentity,
    trusts_host: bool,
) -> SynkResult<(MtlsPeerStream, HandshakeOutcome)> {
    connect_as_info(addr, host_fp, phone, trusts_host, &local_info()).await
}

async fn connect_as_info(
    addr: SocketAddr,
    host_fp: [u8; 32],
    phone: &DeviceIdentity,
    trusts_host: bool,
    info: &LocalInfo,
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
        info,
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
    let peer = h.state.snapshot().connected_peer.unwrap();
    assert_eq!(peer.device_name, "Test Phone");
    assert_eq!(peer.app_version, synk_core::APP_VERSION);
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
    wait_for("the pairing window to close", || {
        !h.state.pairing.mode_open()
    })
    .await;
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
    assert!(!state.input.types_slower());
    assert!(state.config_snapshot().input.remote_input_enabled);

    state
        .apply_settings_patch(&SettingsPatch {
            remote_input_enabled: Some(false),
            pointer_sensitivity: Some(2.0),
            type_slower: Some(true),
            files_receive_enabled: Some(false),
            ..Default::default()
        })
        .unwrap();
    assert!(!state.input.enabled());
    assert!(state.input.types_slower());
    assert!(!state.files_receive_enabled.load(Ordering::Relaxed));
    let saved = store::load_or_create(&state.config_path).unwrap();
    assert!(!saved.input.remote_input_enabled);
    assert_eq!(saved.input.pointer_sensitivity, 2.0);
    assert!(saved.input.type_slower);
    let shown = serde_json::to_value(state.snapshot()).unwrap();
    assert_eq!(shown["config"]["input"]["type_slower"], true);
    let again = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    assert!(again.input.types_slower());
}

/// Counts what it is told.
#[derive(Default)]
struct Notifications(AtomicU64);

impl Notifier for Notifications {
    fn tell(&self, note: Note) {
        let text = "Text garbled in Notepad? Open Synk to fix it.";
        assert_eq!(note, Note::Say(text.into()));
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// A5 of ADVANCED-060: a long text into the Store's Notepad with "Type slower" off raises the notice,
/// which outlives a restart and ends for good with either answer; Windows says it once per run.
#[tokio::test(flavor = "multi_thread")]
async fn the_notepad_notice_stays_until_it_is_answered_and_comes_only_when_it_applies() {
    static LOOKS: AtomicU64 = AtomicU64::new(0);
    static IN_FRONT: StdMutex<Option<&str>> = StdMutex::new(None);
    let front = || {
        let program = lock(&IN_FRONT).map(PathBuf::from);
        LOOKS.fetch_add(1, Ordering::SeqCst);
        program
    };
    let looks = || LOOKS.load(Ordering::SeqCst);
    let store =
        r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_1_x64__a\Notepad\Notepad.exe";
    let slower = |state: &DaemonState, on| {
        let patch: SettingsPatch =
            serde_json::from_value(serde_json::json!({ "type_slower": on })).unwrap();
        state.apply_settings_patch(&patch).unwrap();
    };
    let is_open = |state: &DaemonState| {
        serde_json::to_value(state.snapshot()).unwrap()["notepad_notice"] == true
    };

    let said = Arc::new(Notifications::default());
    let mut services = isolated(&RecordingSink::default());
    services.front_program = front;
    let h = harness_with("notepad-notice", true, services).await;
    h.state.set_notifier(Arc::clone(&said) as Arc<dyn Notifier>);
    let said = || said.0.load(Ordering::SeqCst);
    let (mut phone, _) = h.connect().await.unwrap();

    // A failed lookup, the old Notepad, another program.
    let others = [
        None,
        Some(r"C:\Windows\System32\notepad.exe"),
        Some(r"C:\a\chrome.exe"),
    ];
    for (n, other) in (1..).zip(others) {
        *lock(&IN_FRONT) = other;
        phone.hi.send(long_text(20)).await.unwrap();
        wait_for("the lookup", || looks() == n).await;
    }
    // A short text is not worth a lookup.
    *lock(&IN_FRONT) = Some(store);
    phone.hi.send(long_text(19)).await.unwrap();
    send(&mut phone, 1, TransferKind::File, "a.txt", b"a".to_vec()).await;
    assert_eq!((looks(), said(), is_open(&h.state)), (3, 0, false));

    for id in 2..5 {
        phone.hi.send(long_text(20)).await.unwrap();
        send(&mut phone, id, TransferKind::File, "b.txt", b"b".to_vec()).await;
        wait_for("the notice", || said() == 1).await;
    }
    assert_eq!((looks(), said(), is_open(&h.state)), (4, 1, true));

    // Every next run says it once more, until either answer.
    let run = async |said: u64| {
        let state =
            DaemonState::with_dirs(h.dir.0.join("data"), h.dir.0.join("downloads")).unwrap();
        let notifications = Arc::new(Notifications::default());
        state.set_notifier(Arc::clone(&notifications) as Arc<dyn Notifier>);
        assert_eq!(is_open(&state), said > 0);
        let before = looks();
        for _ in 0..2 {
            notepad_notice::consider(&state, &"a".repeat(20), front);
            wait_for("the notification", || {
                notifications.0.load(Ordering::SeqCst) == said
            })
            .await;
        }
        assert_eq!(looks(), before + said);
        state
    };
    let prefs = h.dir.0.join("data").join(PREFS_FILE);
    let open = fs::read(&prefs).unwrap();
    let state = run(1).await;
    state.dismiss_notepad_notice().unwrap();
    assert!(!is_open(&state));
    run(0).await;

    fs::write(&prefs, open).unwrap();
    let state = run(1).await;
    slower(&state, true);
    assert!(!is_open(&state));
    slower(&state, false);
    run(0).await;
}

/// A6 of ADVANCED-060: the phone hears whether the notice is open when it connects and at each change.
#[tokio::test(flavor = "multi_thread")]
async fn the_phone_follows_the_notepad_notice() {
    let store = || {
        Some(PathBuf::from(
            r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_1_x64__a\Notepad\Notepad.exe",
        ))
    };
    let h = harness_with("notepad-tip", true, isolated(&RecordingSink::default())).await;
    let next = async |phone: &mut SessionHandles| {
        tokio::time::timeout(Duration::from_secs(5), phone.incoming.recv())
            .await
            .expect("a frame")
            .expect("stream open")
    };

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    notepad_notice::consider(&h.state, &"a".repeat(20), store);
    let open = ControlFrame::NotepadTip { open: true };
    assert_eq!(next(&mut phone).await, open);

    let (mut phone, _) = h.connect().await.unwrap();
    assert_eq!(next(&mut phone).await, open, "open at connect");
    h.state.dismiss_notepad_notice().unwrap();
    let ended = ControlFrame::NotepadTip { open: false };
    assert_eq!(next(&mut phone).await, ended);

    // Nothing to say at connect: the first frame is about something else.
    h.state.input.set_enabled(false);
    let (mut phone, _) = h.connect().await.unwrap();
    let first = next(&mut phone).await;
    assert!(
        matches!(first, ControlFrame::HostNotice { .. }),
        "{first:?}"
    );
    let more = tokio::time::timeout(Duration::from_millis(200), phone.incoming.recv()).await;
    assert!(more.is_err(), "{more:?}");
}

/// With "Type slower" on there is nothing to say.
#[tokio::test]
async fn no_notepad_notice_while_typing_slower() {
    let dir = TempDir::new("notepad-slower");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    state.input.set_types_slower(true);
    notepad_notice::consider(&state, &"a".repeat(20), || panic!("no lookup"));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!state.snapshot().notepad_notice);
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
    assert!(
        state.exiting.load(Ordering::Acquire),
        "a launch from now on must start a new Synk"
    );
    input_thread
        .join()
        .expect("the input thread exits when stopped");
    wait_for("the session to end", || !state.sessions.is_active()).await;
}

/// P5 / AC-21 (PCD-11): repeated refusals from one address add one entry, while a second address
/// still gets its own entry (fails if the limit were global).
#[tokio::test(flavor = "multi_thread")]
async fn refusals_are_rate_limited_per_address() {
    let h = harness("knock", true).await;
    let listener_v6 = TcpListener::bind("[::1]:0").await.unwrap();
    let addr_v6 = listener_v6.local_addr().unwrap();
    tokio::spawn(serve(
        Arc::clone(&h.state),
        listener_v6,
        Arc::new(isolated(&RecordingSink::default())),
    ));

    let intruder = DeviceIdentity::generate("intruder").unwrap();
    let host_fp = h.state.identity.fingerprint_sha256;
    for target in [h.addr, addr_v6] {
        for _ in 0..3 {
            assert!(connect_as(target, host_fp, &intruder, false).await.is_err());
        }
    }

    let summary_v4 = server::refusal_summary("127.0.0.1".parse().unwrap());
    let summary_v6 = server::refusal_summary("::1".parse().unwrap());
    wait_for("both per-address refusal entries", || {
        count_activity(&h.state, &summary_v4) == 1 && count_activity(&h.state, &summary_v6) == 1
    })
    .await;
    // Let any further handshake failures be reported before counting again.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count_activity(&h.state, &summary_v4), 1);
    assert_eq!(count_activity(&h.state, &summary_v6), 1);
}

/// P5: refusals are counted per address over a two-minute window.
#[test]
fn refusals_are_reported_once_per_address_per_two_minutes() {
    let start = Instant::now();
    let a: IpAddr = "192.168.1.20".parse().unwrap();
    let b: IpAddr = "192.168.1.21".parse().unwrap();
    let mut notices = RefusalNotices::default();
    let due: Vec<bool> = (0..60)
        .map(|i| notices.due(a, start + Duration::from_secs(2 * i)))
        .collect();
    assert_eq!(
        due.iter().filter(|d| **d).count(),
        1,
        "60 refusals in 2 minutes"
    );
    assert!(due[0]);
    assert!(
        notices.due(b, start + Duration::from_secs(30)),
        "a second address"
    );
    assert!(
        !notices.due(
            "::ffff:192.168.1.21".parse().unwrap(),
            start + Duration::from_secs(31)
        ),
        "the same address written as IPv4-mapped"
    );
    assert!(
        notices.due(a, start + Duration::from_secs(120)),
        "two minutes later"
    );
}

/// P6: clearing "Other activity" leaves the transfer list and the settings alone.
#[test]
fn clearing_activity_empties_the_list_and_nothing_else() {
    let dir = TempDir::new("clear-activity");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let src = dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("later.txt"), b"later").unwrap();
    state.send_paths(&[src.join("later.txt")], false).unwrap();
    state.push_activity("error", "one");
    state.push_activity("input", "two");
    let before = state.snapshot();
    assert_eq!(before.recent_activity.len(), 2);
    assert_eq!(before.transfers.len(), 1);

    state.clear_activity();
    let after = state.snapshot();
    assert!(after.recent_activity.is_empty());
    assert_eq!(after.transfers.len(), 1, "transfers stay");
    assert_eq!(after.transfers[0].id, before.transfers[0].id);
    assert_eq!(
        serde_json::to_value(&after.config).unwrap(),
        serde_json::to_value(&before.config).unwrap()
    );
    assert_eq!(after.trusted_peers.len(), before.trusted_peers.len());
}

/// P7: the start after a crash reports it, until the notice is dismissed; the new keys carry
/// what the later packages fill in.
#[test]
fn a_crash_marker_is_reported_at_the_next_start_until_dismissed() {
    let dir = TempDir::new("crash-marker");
    let data = dir.0.join("data");
    let fresh = DaemonState::with_dirs(data.clone(), dir.0.join("downloads")).unwrap();
    let json = serde_json::to_value(fresh.snapshot()).unwrap();
    assert_eq!(json["crashed_last_run"], false);
    assert!(
        json.get("admin_helper").is_none(),
        "admin_helper must be omitted where there is no helper"
    );
    assert!(json["update"].is_null());
    assert_eq!(json["app"]["version"], synk_core::APP_VERSION);
    assert_eq!(json["app"]["build_commit"], synk_core::BUILD_COMMIT);
    drop(fresh);

    fs::create_dir_all(data.join("logs")).unwrap();
    fs::write(data.join("logs").join(crash::MARKER_FILE), "Panic: boom").unwrap();
    let restarted = DaemonState::with_dirs(data.clone(), dir.0.join("downloads")).unwrap();
    assert!(restarted.snapshot().crashed_last_run);
    restarted.dismiss_crash_notice().unwrap();
    assert!(!restarted.snapshot().crashed_last_run);
    assert!(!data.join("logs").join(crash::MARKER_FILE).exists());
    let again = DaemonState::with_dirs(data, dir.0.join("downloads")).unwrap();
    assert!(!again.snapshot().crashed_last_run);
}

/// P1: the facts a reader gives reach `network{...}` of the snapshot, and a refresh reads again.
#[test]
fn the_network_facts_reach_the_snapshot() {
    use super::network::{Category, Firewall, FirewallRule, LanNetwork, NetworkFacts};

    let dir = TempDir::new("network");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    assert_eq!(
        state.snapshot().network.category,
        "unknown",
        "before any read"
    );
    let reads = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&reads);
    state.start_network_watch(
        Arc::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            NetworkFacts {
                networks: Some(vec![LanNetwork {
                    name: "Cafe Wi-Fi".into(),
                    category: Category::Public,
                    addrs: vec![],
                }]),
                firewall: Some(Firewall {
                    rules: vec![FirewallRule {
                        enabled: false,
                        allow: true,
                        profiles: 2,
                        protocol: crate::firewall::PROTOCOL_ANY,
                    }],
                    on_profiles: 7,
                    block_all_profiles: 0,
                    managed: true,
                }),
                firewall_product: Some("Example Firewall".into()),
                vpn: None,
            }
        }),
        None,
    );
    state.refresh_network();
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.snapshot().network.category == "unknown" {
        assert!(Instant::now() < deadline, "the first read");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        serde_json::to_value(state.snapshot()).unwrap()["network"],
        serde_json::json!({
            "category": "public", "firewall_rule": "disabled",
            "firewall_product": "Example Firewall", "vpn": null, "managed": true, "block_all": false,
            "fixable": false, "allowed_on_private": false, "public_networks": ["Cafe Wi-Fi"]
        })
    );
    let before = reads.load(Ordering::Relaxed);
    state.refresh_network();
    while reads.load(Ordering::Relaxed) == before {
        assert!(Instant::now() < deadline, "the refresh");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// AC-12, AC-13, AC-15, AC-27 (PCD-3, INV-3): `fix_firewall` runs Synk's elevated
/// `--fix-firewall allow-private|allow-domain` mode for the network's own category, leaves Public
/// allow untouched, refuses Public networks, and supports Domain networks.
#[test]
fn fix_firewall_preserves_public_rules_refuses_public_and_handles_domain() {
    use super::network::{Category, Firewall, FirewallRule, LanNetwork, NetworkFacts};
    use crate::firewall::{Elevated, PROFILE_DOMAIN, PROFILE_PRIVATE, PUBLIC_REFUSED};

    const PRIVATE: i32 = 2;
    const PUBLIC: i32 = 4;

    let exe = Path::new(r"C:\Users\Tom&Anna\Synk\synk-windows.exe");

    // AC-12: user rules = Synk allow on Public + Synk block on Private, current category Private.
    let dir = TempDir::new("fw-private");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let rules = Arc::new(StdMutex::new(vec![
        FirewallRule {
            enabled: true,
            allow: true,
            profiles: PUBLIC,
            protocol: crate::firewall::PROTOCOL_ANY,
        },
        FirewallRule {
            enabled: true,
            allow: false,
            profiles: PRIVATE,
            protocol: crate::firewall::PROTOCOL_ANY,
        },
    ]));
    let rules_reader = Arc::clone(&rules);
    state.start_network_watch(
        Arc::new(move || NetworkFacts {
            networks: Some(vec![LanNetwork {
                name: "Wi-Fi".into(),
                category: Category::Private,
                addrs: vec![],
            }]),
            firewall: Some(Firewall {
                rules: lock(&rules_reader).clone(),
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        }),
        None,
    );
    state.reload_network();
    assert_eq!(state.snapshot().network.firewall_rule, "blocked");
    assert!(state.snapshot().network.fixable);

    let mut ran_args = None;
    let after = state
        .fix_firewall(exe, |program, arguments| {
            ran_args = Some((program.to_owned(), arguments.to_owned()));
            // Simulate `--fix-firewall allow-private`: add the Private allow, remove the Private block.
            let mut list = lock(&rules);
            list.retain(|r| r.profiles & PUBLIC != 0);
            list.push(FirewallRule {
                enabled: true,
                allow: true,
                profiles: PROFILE_PRIVATE,
                protocol: crate::firewall::PROTOCOL_ANY,
            });
            drop(list);
            Elevated::Exited(0)
        })
        .unwrap();
    let (program, arguments) = ran_args.expect("elevate ran");
    assert_eq!(program, exe);
    assert_eq!(arguments, "--fix-firewall allow-private");
    assert_eq!(after.network.firewall_rule, "ok");
    assert!(!after.network.fixable);
    assert!(
        lock(&rules)
            .iter()
            .any(|r| r.enabled && r.allow && r.profiles == PUBLIC),
        "Public allow rule must remain untouched"
    );

    // AC-13: current category Public -> fixable=false, fix_firewall returns Decision error and runs nothing.
    let dir_pub = TempDir::new("fw-public");
    let pub_state =
        DaemonState::with_dirs(dir_pub.0.join("data"), dir_pub.0.join("downloads")).unwrap();
    pub_state.start_network_watch(
        Arc::new(|| NetworkFacts {
            networks: Some(vec![LanNetwork {
                name: "Ethernet".into(),
                category: Category::Public,
                addrs: vec![],
            }]),
            firewall: Some(Firewall {
                rules: vec![],
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        }),
        None,
    );
    pub_state.reload_network();
    assert!(!pub_state.snapshot().network.fixable);
    let mut ran = false;
    let err = pub_state
        .fix_firewall(exe, |_, _| {
            ran = true;
            Elevated::Exited(0)
        })
        .unwrap_err();
    assert_eq!(err, PUBLIC_REFUSED);
    assert!(!ran, "elevate must not run on Public networks");

    // AC-15: current category Domain, rule missing -> fixable true before, adds Domain allow, ok after.
    let dir_dom = TempDir::new("fw-domain");
    let dom_state =
        DaemonState::with_dirs(dir_dom.0.join("data"), dir_dom.0.join("downloads")).unwrap();
    let dom_rules = Arc::new(StdMutex::new(Vec::<FirewallRule>::new()));
    let dom_reader = Arc::clone(&dom_rules);
    dom_state.start_network_watch(
        Arc::new(move || NetworkFacts {
            networks: Some(vec![LanNetwork {
                name: "Corp".into(),
                category: Category::Domain,
                addrs: vec![],
            }]),
            firewall: Some(Firewall {
                rules: lock(&dom_reader).clone(),
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        }),
        None,
    );
    dom_state.reload_network();
    assert_eq!(dom_state.snapshot().network.firewall_rule, "missing");
    assert!(dom_state.snapshot().network.fixable);
    let mut dom_args = None;
    let dom_after = dom_state
        .fix_firewall(exe, |program, arguments| {
            dom_args = Some((program.to_owned(), arguments.to_owned()));
            lock(&dom_rules).push(FirewallRule {
                enabled: true,
                allow: true,
                profiles: PROFILE_DOMAIN,
                protocol: crate::firewall::PROTOCOL_ANY,
            });
            Elevated::Exited(0)
        })
        .unwrap();
    let (dom_prog, dom_arg_str) = dom_args.expect("elevate ran for Domain");
    assert_eq!(dom_prog, exe);
    assert_eq!(dom_arg_str, "--fix-firewall allow-domain");
    assert_eq!(dom_after.network.firewall_rule, "ok");
    assert!(!dom_after.network.fixable);
}

/// A session with a paired phone stamps `trusted_peers[].last_connected_unix`.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_notes_when_the_phone_connected() {
    let h = harness("last-connected", true).await;
    let json = |state: &DaemonState| serde_json::to_value(state.snapshot()).unwrap();
    assert_eq!(json(&h.state)["trusted_peers"][0]["last_connected_unix"], 0);
    let (_phone, _) = h.connect().await.unwrap();
    wait_for("the connection to be noted", || {
        json(&h.state)["trusted_peers"][0]["last_connected_unix"]
            .as_u64()
            .is_some_and(|at| at > 0)
    })
    .await;
}

/// AC-19 (PCD-8): connecting writes the trust file once without holding the trust-store lock
/// during the disk write, so readers (accept, snapshot) are never blocked by fsync.
#[tokio::test(flavor = "multi_thread")]
async fn connect_writes_trust_file_once_without_holding_the_trust_store_lock() {
    let h = harness("trust-no-lock", true).await;
    let writes = Arc::new(AtomicU64::new(0));
    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let entered = StdMutex::new(entered_tx);
    let release = StdMutex::new(release_rx);
    let writes_in = Arc::clone(&writes);
    write_lock(&h.state.trust_store).set_writer(Arc::new(move |path, bytes| {
        writes_in.fetch_add(1, Ordering::Relaxed);
        let _ = lock(&entered).send(());
        let _ = lock(&release).recv_timeout(Duration::from_secs(3));
        write_atomic(path, bytes)
    }));

    let (_phone, _) = h.connect().await.unwrap();
    entered_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("connect must trigger a trust-store write");

    // While the disk write is blocked, another reader must NOT be blocked on trust_store.
    let read_guard = h.state.trust_store.try_read();
    let _ = release_tx.send(());
    assert!(
        read_guard.is_ok(),
        "trust_store lock must not be held while writing to disk"
    );
    drop(read_guard);

    wait_for("last_connected_unix updated", || {
        h.state.snapshot().trusted_peers[0].peer.last_connected_unix > 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        writes.load(Ordering::Relaxed),
        1,
        "connect must write the trust file at most once per established session"
    );
}

#[test]
fn notices_come_at_most_once_per_window_for_each_kind() {
    let dir = TempDir::new("notice");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    assert!(state.notice_due(Notice::HandshakeCapacity));
    assert!(!state.notice_due(Notice::HandshakeCapacity));
    assert!(
        state.notice_due(Notice::PairingFailed),
        "another kind has its own clock"
    );
    lock(&state.notices)[Notice::HandshakeCapacity as usize] =
        Instant::now().checked_sub(Duration::from_secs(11));
    assert!(state.notice_due(Notice::HandshakeCapacity));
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
            app_version: "0.5.0".into(),
            features: 0,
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
    assert_eq!(
        count_activity(
            &h.state,
            &server::refusal_summary("127.0.0.1".parse().unwrap())
        ),
        1
    );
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
    let tablet_info = LocalInfo {
        device_id: "tablet-1".into(),
        device_name: "Tablet".into(),
        udp_port: 0,
        features: FEATURE_USER_INITIATED,
    };
    let (stream, _) = connect_as_info(
        h.addr,
        h.state.identity.fingerprint_sha256,
        &tablet,
        true,
        &tablet_info,
    )
    .await
    .unwrap();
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

/// A `KeyEvent` frame with `chars` letters: over 10 ms of typing each.
fn long_text(chars: usize) -> ControlFrame {
    ControlFrame::KeyEvent(KeyEventFrame {
        text: "a".repeat(chars),
        virtual_key: 0,
        is_down: true,
    })
}

/// T7 of TYPING-060: while a long text is typed the session goes on answering.
#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_completes_while_a_long_text_is_typed() {
    let desktop = RecordingSink::default();
    let h = harness_with("typing-transfer", true, isolated(&desktop)).await;
    let (mut phone, _) = h.connect().await.unwrap();
    phone.hi.send(long_text(4000)).await.unwrap();
    wait_for("the typing to start", || {
        desktop.0.load(Ordering::Relaxed) > 0
    })
    .await;
    let sent = send(&mut phone, 1, TransferKind::File, "a.bin", vec![1; 4096]).await;
    assert_eq!(sent, (true, String::new()));
    // Two events per character.
    let typed = desktop.0.load(Ordering::Relaxed);
    assert!(typed < 8000, "the transfer waited for the typing");
}

/// T5 of TYPING-060: turning remote input off, another phone taking over and the session ending
/// each stop a text that is being typed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_text_stops_when_input_goes_off_or_the_session_is_replaced_or_ends() {
    let desktop = RecordingSink::default();
    let h = harness_with("typing-stops", true, isolated(&desktop)).await;
    let phone_b = DeviceIdentity::generate("phone-b").unwrap();
    h.state
        .pin_peer(
            "phone-b".into(),
            "Phone B".into(),
            phone_b.fingerprint_sha256,
        )
        .unwrap();
    let count = || desktop.0.load(Ordering::Relaxed);
    let typing = async |phone: &SessionHandles| {
        let before = count();
        phone.hi.send(long_text(4000)).await.unwrap();
        wait_for("the typing to start", || count() > before).await;
    };
    let assert_stopped = async |why: &str| {
        // At most the keystroke that was going out just then.
        let at = count();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(count() <= at + 2, "still typing after {why}");
    };

    let (phone, _) = h.connect().await.unwrap();
    typing(&phone).await;
    for on in [false, true] {
        let patch = SettingsPatch {
            remote_input_enabled: Some(on),
            ..Default::default()
        };
        h.state.apply_settings_patch(&patch).unwrap();
        assert_stopped("input was switched").await;
    }

    // A phone that does not answer the goodbye keeps its session's teardown waiting.
    drop(phone);
    wait_for("the session to end", || !h.state.sessions.is_active()).await;
    let (phone, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (_unread, mut writer) = phone.into_split();
    let before = count();
    writer.send(&long_text(4000)).await.unwrap();
    wait_for("the typing to start", || count() > before).await;
    let first = h.state.sessions.current().unwrap();
    let info = LocalInfo {
        features: FEATURE_USER_INITIATED,
        ..local_info()
    };
    let host_fp = h.state.identity.fingerprint_sha256;
    let (stream, _) = connect_as_info(h.addr, host_fp, &phone_b, true, &info)
        .await
        .unwrap();
    let (reader, writer) = stream.into_split();
    let phone_b = Session::start(reader, writer);
    wait_for("the second phone", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.generation > first.generation)
    })
    .await;
    assert_stopped("another phone took over").await;

    typing(&phone_b).await;
    drop(phone_b);
    wait_for("the session to end", || !h.state.sessions.is_active()).await;
    assert_stopped("the session ended").await;
}

/// A notifier that remembers what it was told.
#[derive(Default)]
struct Told(StdMutex<Vec<Note>>);

impl Notifier for Told {
    fn tell(&self, note: Note) {
        lock(&self.0).push(note);
    }
}

/// The note that announces the received row `name`.
fn arrived(h: &Harness, name: &str) -> Note {
    Note::Received {
        id: files::row(h, name).id,
        name: name.into(),
    }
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
    assert_eq!(*lock(&told.0), [Note::Image, Note::Image]);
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
    assert_eq!(*lock(&told.0), [Note::Image]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_received_file_is_announced_with_a_notification() {
    let told = Arc::new(Told::default());
    let h = harness("file-notice", true).await;
    h.state.set_notifier(told.clone());
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    assert_eq!(
        send(&mut phone, 1, TransferKind::File, "a.txt", b"hi".to_vec()).await,
        (true, String::new())
    );
    wait_for("the notification", || !lock(&told.0).is_empty()).await;
    assert_eq!(*lock(&told.0), [arrived(&h, "a.txt")]);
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
        app_version: "0.5.0".into(),
        features: 0,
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

/// Sink whose refusal can be flipped live to test `HostNotice` over a real loopback session.
#[derive(Clone, Default)]
struct RefusableSink {
    refuse: Arc<AtomicBool>,
}

impl InputSink for RefusableSink {
    fn inject(&mut self, inputs: &[INPUT]) -> u32 {
        if self.refuse.load(Ordering::SeqCst) {
            0
        } else {
            u32::try_from(inputs.len()).unwrap()
        }
    }
}

/// P10: a refusing input sink sends `HostNotice` with the fallback block value within ~1 s of
/// refused input, sends `0` within ~1 s after the block ends, and sends one frame per change.
#[tokio::test(flavor = "multi_thread")]
async fn p10_blocked_input_sends_host_notice_once_per_change_over_loopback() {
    let dir = TempDir::new("p10-host-notice");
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
    let sink = RefusableSink::default();
    let refuse = Arc::clone(&sink.refuse);
    let started = start(
        Arc::clone(&state),
        Listen {
            control: loopback(0),
            input: loopback(0),
            discovery_port: None,
        },
        Services::isolated(move || Box::new(sink.clone())),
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
    let mut phone_session = Session::start(reader, writer);
    wait_for("the session", || state.sessions.is_active()).await;

    let (notice_tx, mut notice_rx) = tokio::sync::mpsc::unbounded_channel();
    let collector = tokio::spawn(async move {
        while let Some(frame) = phone_session.incoming.recv().await {
            if let ControlFrame::HostNotice {
                input_block,
                helper_on,
            } = frame
            {
                let _ = notice_tx.send((Instant::now(), input_block, helper_on));
            }
        }
    });

    let sender = UdpInputSender::connect(input_addr, &outcome.udp_key).unwrap();
    let send_move = || {
        sender
            .send(&InputState {
                dx: 8,
                ..InputState::default()
            })
            .unwrap();
    };

    // Before any refusal, accepted input stays at the implicit (0, false) with no HostNotice.
    send_move();
    wait_for("initial accepted packet", || state.input.packets() >= 1).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        notice_rx.try_recv().is_err(),
        "no HostNotice when input flows normally"
    );

    // Turning on refusals while input arrives must produce HostNotice(2, false) within ~1 s
    // (1.5 s allowance covers the 1 s housekeeping interval + Windows timer resolution).
    refuse.store(true, Ordering::SeqCst);
    let block_started = Instant::now();
    send_move();
    let (at, block, helper_on) =
        tokio::time::timeout(Duration::from_millis(1500), notice_rx.recv())
            .await
            .expect("HostNotice did not arrive within 1.5 s of refused input")
            .expect("collector channel closed");
    assert_eq!((block, helper_on), (2, false));
    assert!(
        at.duration_since(block_started) <= Duration::from_millis(1500),
        "HostNotice took {:?}",
        at.duration_since(block_started)
    );
    assert_eq!(state.snapshot().input_block, 2);

    // Continued refusals across another 1 s tick must NOT send a duplicate HostNotice.
    for _ in 0..7 {
        send_move();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        notice_rx.try_recv().is_err(),
        "repeated refusals must not emit a duplicate HostNotice"
    );

    // Ending the block: an accepted packet clears `is_blocked()` so `HostNotice(0, false)`
    // arrives within ~1 s even if another failure happened earlier in the same tick window.
    refuse.store(false, Ordering::SeqCst);
    let block_ended = Instant::now();
    send_move();
    let (at_clear, cleared, helper_clear) =
        tokio::time::timeout(Duration::from_millis(1500), notice_rx.recv())
            .await
            .expect("clearing HostNotice did not arrive within 1.5 s")
            .expect("collector channel closed");
    assert_eq!((cleared, helper_clear), (0, false));
    assert!(
        at_clear.duration_since(block_ended) <= Duration::from_millis(1500),
        "clearing HostNotice took {:?}",
        at_clear.duration_since(block_ended)
    );
    assert_eq!(state.snapshot().input_block, 0);

    // Further accepted input across another tick must NOT send a duplicate (0, false) frame.
    send_move();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(
        notice_rx.try_recv().is_err(),
        "steady unblocked state must not repeat HostNotice(0, false)"
    );

    state.shutdown();
    input_thread.join().unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), collector).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn input_block_resets_immediately_when_session_ends() {
    let h = harness("block-disconnect", true).await;
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let session = h.state.sessions.current().unwrap();
    h.state.set_input_block(Some(&session), 2);
    assert_eq!(h.state.snapshot().input_block, 2);

    drop(session);
    drop(phone);
    wait_for("the session to end", || !h.state.sessions.is_active()).await;
    let snap = h.state.snapshot();
    assert!(snap.connected_peer.is_none());
    assert_eq!(
        snap.input_block, 0,
        "input_block must reset immediately on disconnect"
    );
}

#[test]
fn window_visibility_predicate_requires_visible_and_not_minimized() {
    let err = || Err(tauri::Error::WindowNotFound);
    assert!(is_window_shown(&Ok(true), &Ok(false)));
    assert!(!is_window_shown(&Ok(false), &Ok(false)), "hidden");
    assert!(!is_window_shown(&Ok(true), &Ok(true)), "minimized");
    assert!(!is_window_shown(&Ok(false), &Ok(true)), "hidden+minimized");
    assert!(!is_window_shown(&err(), &Ok(false)), "visible query failed");
    assert!(
        !is_window_shown(&Ok(true), &err()),
        "minimized query failed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn network_five_second_refresh_runs_only_while_window_is_visible() {
    use std::sync::OnceLock;

    use super::network::NetworkFacts;

    type AdapterSlot = StdMutex<Option<Box<dyn Fn() + Send + Sync>>>;
    static ADAPTER_CB: OnceLock<AdapterSlot> = OnceLock::new();
    fn capture_watch(cb: Box<dyn Fn() + Send + Sync>) -> bool {
        *lock(ADAPTER_CB.get_or_init(|| StdMutex::new(None))) = Some(cb);
        true
    }

    let dir = TempDir::new("network-visible-only");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let reads = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&reads);
    state.start_network_watch(
        Arc::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
            NetworkFacts::default()
        }),
        Some(capture_watch),
    );

    // With the window closed at startup, no firewall/network read runs yet (facts are stale).
    assert!(state.is_network_stale());
    assert_eq!(reads.load(Ordering::Relaxed), 0);

    let hk = tokio::spawn(server::run_housekeeping_every(
        Arc::clone(&state),
        false,
        false,
        Duration::from_millis(20),
    ));

    // Closed (override 0): >10 ticks -> no periodic refresh.
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(
        reads.load(Ordering::Relaxed),
        0,
        "closed window must not poll"
    );

    // Created, but hidden or minimized (override 1): >10 ticks -> still no periodic refresh.
    state.test_window_visible.store(1, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(
        reads.load(Ordering::Relaxed),
        0,
        "hidden or minimized window must not poll"
    );

    // Visible and unminimized (override 2): refreshes immediately for stale facts, then periodically.
    state.test_window_visible.store(2, Ordering::Relaxed);
    wait_for("visible periodic read", || {
        reads.load(Ordering::Relaxed) >= 2
    })
    .await;

    // Minimized again: stops polling (after letting any in-flight tick finish).
    state.test_window_visible.store(1, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let settled = reads.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(260)).await;
    assert_eq!(
        reads.load(Ordering::Relaxed),
        settled,
        "polling stops once minimized or hidden"
    );

    // Adapter-change callback while hidden marks facts stale without reading.
    lock(ADAPTER_CB.get().unwrap()).as_ref().unwrap()();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(state.is_network_stale());
    assert_eq!(
        reads.load(Ordering::Relaxed),
        settled,
        "adapter change while hidden must not read"
    );

    // Explicit refresh (window open) reads once and clears the stale flag.
    state.refresh_network();
    wait_for("explicit refresh", || {
        reads.load(Ordering::Relaxed) == settled + 1
    })
    .await;
    assert!(!state.is_network_stale());

    hk.abort();
}

/// AC-16 (PCD-4 / PCD-5, INV-5): with the window closed, 10 interface-change events and a
/// connected idle phone over 60 ticks (60 s on an injected clock) perform zero network/firewall
/// reads and zero system looks; opening the window triggers one read.
#[tokio::test(flavor = "multi_thread")]
async fn idle_closed_window_does_zero_network_and_system_look_reads() {
    use std::sync::OnceLock;

    use super::blocked::SystemView;
    use super::network::NetworkFacts;

    type AdapterSlot = StdMutex<Option<Box<dyn Fn() + Send + Sync>>>;
    static IDLE_ADAPTER_CB: OnceLock<AdapterSlot> = OnceLock::new();
    fn capture_idle_watch(cb: Box<dyn Fn() + Send + Sync>) -> bool {
        *lock(IDLE_ADAPTER_CB.get_or_init(|| StdMutex::new(None))) = Some(cb);
        true
    }

    let h = harness("idle-closed", true).await;
    let (_phone, _) = h.connect().await.unwrap();
    wait_for("session active", || h.state.sessions.is_active()).await;

    let net_reads = Arc::new(AtomicU64::new(0));
    let net_counter = Arc::clone(&net_reads);
    h.state.start_network_watch(
        Arc::new(move || {
            net_counter.fetch_add(1, Ordering::Relaxed);
            NetworkFacts::default()
        }),
        Some(capture_idle_watch),
    );

    // 10 interface-change events while the window is closed.
    for _ in 0..10 {
        lock(IDLE_ADAPTER_CB.get().unwrap()).as_ref().unwrap()();
    }

    // Run 60 housekeeping ticks (60 s simulated) while the phone is connected and idle.
    let base = Instant::now();
    let clock_secs = Arc::new(AtomicU64::new(0));
    let clock_ref = Arc::clone(&clock_secs);
    let look_calls = Arc::new(AtomicU64::new(0));
    let look_counter = Arc::clone(&look_calls);
    let hk = tokio::spawn(server::run_housekeeping_with(
        Arc::clone(&h.state),
        false,
        Duration::from_millis(5),
        move || base + Duration::from_secs(clock_ref.fetch_add(1, Ordering::Relaxed)),
        move || {
            look_counter.fetch_add(1, Ordering::Relaxed);
            SystemView::UNKNOWN
        },
    ));

    wait_for("60 housekeeping ticks", || {
        clock_secs.load(Ordering::Relaxed) >= 60
    })
    .await;
    // Allow any mistakenly queued network read to land.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        net_reads.load(Ordering::Relaxed),
        0,
        "window closed: zero firewall/network reads across 10 interface changes and 60 s idle"
    );
    assert_eq!(
        look_calls.load(Ordering::Relaxed),
        0,
        "connected idle phone: zero system looks over 60 s"
    );

    // Positive control 1: opening the window triggers one read (from the stale flag / open).
    hk.abort();
    h.state.test_window_visible.store(2, Ordering::Relaxed);
    h.state.refresh_network();
    wait_for("one read when window opens", || {
        net_reads.load(Ordering::Relaxed) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(net_reads.load(Ordering::Relaxed), 1);

    // Positive control 2: when input arrives, SystemLook runs.
    let look_calls2 = Arc::new(AtomicU64::new(0));
    let look_counter2 = Arc::clone(&look_calls2);
    let hk2 = tokio::spawn(server::run_housekeeping_with(
        Arc::clone(&h.state),
        false,
        Duration::from_millis(5),
        Instant::now,
        move || {
            look_counter2.fetch_add(1, Ordering::Relaxed);
            SystemView::UNKNOWN
        },
    ));
    h.state.input.note_key();
    wait_for("system look runs when input arrives", || {
        look_calls2.load(Ordering::Relaxed) >= 1
    })
    .await;
    hk2.abort();
}

#[test]
fn settings_patch_updates_check_on_open_persists_without_clobbering_send_to_menu() {
    let dir = TempDir::new("updates-prefs");
    let data = dir.0.join("data");
    let downloads = dir.0.join("downloads");

    if crate::update::UPDATER_ENABLED {
        let state = DaemonState::with_dirs(data.clone(), downloads.clone()).unwrap();
        let initial_json = serde_json::to_value(state.snapshot()).unwrap();
        assert_eq!(initial_json["config"]["updates"]["check_on_open"], true);

        let patch: SettingsPatch =
            serde_json::from_str(r#"{"updates":{"check_on_open":false}}"#).unwrap();
        state.apply_settings_patch(&patch).unwrap();
        assert!(!state.snapshot().config.updates.unwrap().check_on_open);

        // Changing `send_to_menu` afterwards must preserve `updates.check_on_open = false`.
        let send_to_patch: SettingsPatch =
            serde_json::from_str(r#"{"send_to_menu":false}"#).unwrap();
        state.apply_settings_patch(&send_to_patch).unwrap();

        let reloaded = DaemonState::with_dirs(data, downloads).unwrap();
        let reloaded_snap = reloaded.snapshot();
        assert!(!reloaded_snap.config.files.send_to_menu);
        assert!(!reloaded_snap.config.updates.unwrap().check_on_open);
    } else {
        let state = DaemonState::with_dirs(data, downloads).unwrap();
        let initial_json = serde_json::to_value(state.snapshot()).unwrap();
        assert!(initial_json["config"].get("updates").is_none());
        assert!(initial_json["update"].is_null());
    }
}

/// AC-43 (LOW-6): a dismiss reads the saved dismissed version under `settings_gate`, so a newer
/// version saved while it waited for the gate is not overwritten by an older one.
#[test]
fn dismiss_keeps_a_newer_dismissed_version_saved_while_it_waited() {
    if !crate::update::UPDATER_ENABLED {
        return;
    }
    let dir = TempDir::new("dismiss-race");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let gate = lock(&state.settings_gate);
    let (tx, rx) = mpsc::channel();
    let worker_state = Arc::clone(&state);
    std::thread::spawn(move || tx.send(worker_state.dismiss_update("0.5.2")).unwrap());
    // Long enough for the dismiss to read the saved version (if it reads before the gate).
    std::thread::sleep(Duration::from_millis(300));
    state
        .write_prefs_locked(|p| p.updates.dismissed_version = Some("0.5.3".to_owned()))
        .unwrap();
    drop(gate);
    rx.recv_timeout(Duration::from_secs(5))
        .expect("dismiss must finish once the gate is free")
        .unwrap();
    assert_eq!(
        lock(&state.prefs).updates.dismissed_version.as_deref(),
        Some("0.5.3")
    );
    let saved = fs::read_to_string(dir.0.join("data").join(PREFS_FILE)).unwrap();
    assert!(saved.contains("dismissed_version = \"0.5.3\""), "{saved}");
}

/// AC-39 (LIFECYCLE-5): an unreadable `windows.toml` is renamed to `windows.toml.bad`, update
/// checks start OFF, one activity entry is added, and other settings default.
#[test]
fn unreadable_windows_toml_is_moved_to_bad_disables_updates_and_logs_activity() {
    let dir = TempDir::new("bad-windows-toml");
    let data = dir.0.join("data");
    let downloads = dir.0.join("downloads");
    fs::create_dir_all(&data).unwrap();
    let corrupt = "send_to_menu = false\n[updates]\ncheck_on_open = \"no\"\n";
    fs::write(data.join("windows.toml"), corrupt).unwrap();

    let state = DaemonState::with_dirs(data.clone(), downloads.clone()).unwrap();
    let snap = state.snapshot();
    assert!(
        data.join("windows.toml.bad").is_file(),
        "unreadable windows.toml must be renamed to windows.toml.bad"
    );
    assert_eq!(
        fs::read_to_string(data.join("windows.toml.bad")).unwrap(),
        corrupt
    );
    assert!(
        !data.join("windows.toml").exists(),
        "original unreadable file must have been moved aside"
    );
    assert!(
        snap.config.files.send_to_menu,
        "other settings must fall back to defaults"
    );
    #[cfg(not(feature = "store"))]
    assert!(
        !snap.config.updates.as_ref().unwrap().check_on_open,
        "update checks must start OFF after an unreadable windows.toml"
    );
    assert_eq!(
        snap.recent_activity.len(),
        1,
        "exactly one activity entry must be recorded"
    );

    // Non-UTF-8 bytes are also unreadable and overwrite any prior .bad copy.
    let raw_bad = [0xFFu8, 0xFE, 0x00, b'x'];
    fs::write(data.join("windows.toml"), raw_bad).unwrap();
    let state2 = DaemonState::with_dirs(data.clone(), downloads).unwrap();
    let snap2 = state2.snapshot();
    assert_eq!(fs::read(data.join("windows.toml.bad")).unwrap(), raw_bad);
    #[cfg(not(feature = "store"))]
    assert!(!snap2.config.updates.as_ref().unwrap().check_on_open);
    assert!(snap2.config.files.send_to_menu);
    assert_eq!(snap2.recent_activity.len(), 1);
}

/// AC-28 (FAILURE-1): tray Quit and `--quit` run `DaemonState::shutdown()`, which closes the live
/// session orderly and waits boundedly so the phone receives TLS `close_notify` (`PeerEnded`,
/// mapped by `synk-ffi` to `Disconnected.code = "host_closed"`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_closes_live_session_orderly_so_phone_sees_peer_ended() {
    let h = harness("orderly-quit", true).await;
    let (stream, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (reader, writer) = stream.into_split();
    let mut phone = Session::start(reader, writer);
    wait_for("session live", || h.state.sessions.current().is_some()).await;

    let state = Arc::clone(&h.state);
    tokio::task::spawn_blocking(move || state.shutdown())
        .await
        .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(5), phone.closed.wait())
        .await
        .expect("phone session must end promptly");
    assert!(
        matches!(&*end, SessionEnd::PeerEnded),
        "user quit / --quit must close orderly (PeerEnded -> host_closed), got {end:?}"
    );

    // Update hand-over marks abrupt shutdown so the phone sees an error and auto-reconnects.
    let h2 = harness("abrupt-update-exit", true).await;
    let (stream2, _) = h2.connect_raw(&h2.phone, true).await.unwrap();
    let (r2, w2) = stream2.into_split();
    let mut phone2 = Session::start(r2, w2);
    wait_for("session live", || h2.state.sessions.current().is_some()).await;
    h2.state.mark_abrupt_shutdown();
    let state2 = Arc::clone(&h2.state);
    tokio::task::spawn_blocking(move || state2.shutdown())
        .await
        .unwrap();
    let end2 = tokio::time::timeout(Duration::from_secs(5), phone2.closed.wait())
        .await
        .expect("phone session must end promptly");
    assert!(
        !matches!(&*end2, SessionEnd::PeerEnded),
        "updater exit must stay abrupt so phone reconnects, got {end2:?}"
    );
}

/// AC-30 (FAILURE-3): a paired phone removed while its reconnect handshake is in flight never
/// goes live, never publishes an input slot, and gets refused/closed by the PC.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phone_removed_mid_reconnect_handshake_never_goes_live_and_is_refused() {
    let h = harness("remove-mid-handshake", true).await;
    let host_fp = h.state.identity.fingerprint_sha256;
    let cfg =
        build_client_config(&h.phone, PeerTrustMode::Pinned(HashSet::from([host_fp]))).unwrap();
    // Gate 1: complete mTLS while the phone is still trusted, then hold before sending Hello.
    let mut stream = connect_mtls(h.addr, cfg).await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    // User removes the phone on the PC while its reconnect handshake is parked awaiting Hello.
    h.state.remove_peer("phone-1").unwrap();

    // Release the handshake: the PC must refuse it and never make the session live. AC-47: the
    // refusal is a clean close before any frame (no `Ping`), which the phone reads as a PC that no
    // longer trusts it.
    handshake(
        &mut stream,
        Role::Phone,
        &local_info(),
        true,
        h.phone.fingerprint_sha256,
        &Approve,
    )
    .await
    .expect("the PC answers the Hello of a phone it trusted at TLS time");
    let (mut reader, _writer) = stream.into_split();
    let first = tokio::time::timeout(Duration::from_secs(3), reader.recv())
        .await
        .expect("the PC must end the connection");
    assert!(
        matches!(first, Err(SynkError::PeerClosed)) && reader.ended_cleanly(),
        "expected a clean close before any frame, got {first:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        h.state.sessions.current().is_none(),
        "removed phone must never become the live session"
    );
    assert!(
        !h.state.input.is_published(),
        "removed phone must never publish an input slot"
    );
    assert!(
        !h.state
            .snapshot()
            .recent_activity
            .iter()
            .any(|a| a.kind == "connect"),
        "removed phone must not record a connect activity"
    );
}

/// AC-32, AC-48 (HOSTILE-2, R2-10): an untrusted source that stalls across pre-SAS steps frees
/// the single untrusted-handshake slot within the stated bound (12 s, at most 15 s). It waits 9 s
/// before its Hello and then stalls on `PairCommit`, so the 10 s per-step limits alone would hold
/// the slot 19 s: only the overall pre-prompt bound frees it in time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stalling_untrusted_source_frees_slot_within_bound() {
    assert!(synk_core::session::PRE_PROMPT_TIMEOUT <= Duration::from_secs(15));
    let h = harness("hostile2-slot", false).await;
    h.state.pairing.open_mode();

    let attacker = DeviceIdentity::generate("attacker").unwrap();
    let cfg = build_client_config(&attacker, PeerTrustMode::PairingOnly).unwrap();
    let mut stream = connect_mtls(h.addr, cfg).await.unwrap();
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(9)).await;
    stream
        .send(&ControlFrame::Hello {
            device_id: "attacker".into(),
            device_name: "Attacker".into(),
            udp_port: 0,
            knows_peer: false,
            app_version: synk_core::APP_VERSION.to_owned(),
            features: 0,
        })
        .await
        .unwrap();
    let _host_hello = stream.recv().await.unwrap();
    assert!(
        h.state.pairing.try_begin_attempt().is_none(),
        "the stalling source holds the slot"
    );

    while h.state.pairing.try_begin_attempt().is_none() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "slot held past the 15 s bound"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(stream);
}

/// AC-36 (TRUTH-2, contract 7): `connected_peer.delay_ms` is absent before the first RTT sample,
/// and equals half the smallest of the last 8 round-trip samples rounded to one decimal (e.g.
/// samples 9, 4, 6 ms -> `delay_ms = 2.0`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connected_peer_delay_ms_is_half_of_min_rtt_and_absent_before_first_sample() {
    let h = harness("delay-ms", true).await;
    let (stream, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (reader, writer) = stream.into_split();
    let _phone = Session::start(reader, writer);
    wait_for("session live", || h.state.sessions.current().is_some()).await;

    let session = h.state.sessions.current().unwrap();
    // Wait for the real loopback Ping/Pong to populate rtt_min_us, proving live wiring.
    wait_for("live RTT sample populates delay_ms", || {
        h.state
            .snapshot()
            .connected_peer
            .and_then(|p| p.delay_ms)
            .is_some()
    })
    .await;

    // Pre-sample state: `delay_ms` is omitted from JSON when `rtt_min_us == 0`.
    session.rtt_us.store(0, Ordering::Relaxed);
    session.rtt_min_us.store(0, Ordering::Relaxed);
    let snap_before = serde_json::to_value(h.state.snapshot()).unwrap();
    assert!(
        snap_before["connected_peer"].get("delay_ms").is_none(),
        "delay_ms must be absent before the first RTT sample: {}",
        snap_before["connected_peer"]
    );

    // RTT samples 9 ms, 4 ms, 6 ms (last = 6 ms, min of window = 4 ms -> delay = 2.0 ms).
    let samples_us = [9_000u64, 4_000, 6_000];
    let min_us = *samples_us.iter().min().unwrap();
    session.rtt_us.store(6_000, Ordering::Relaxed);
    session.rtt_min_us.store(min_us, Ordering::Relaxed);
    let snap_after = serde_json::to_value(h.state.snapshot()).unwrap();
    assert_eq!(
        snap_after["connected_peer"]["delay_ms"],
        serde_json::json!(2.0),
        "delay_ms must be half of min(9, 4, 6) ms = 2.0: {}",
        snap_after["connected_peer"]
    );
    // One-decimal rounding check: 2.8 ms RTT -> 1.4 ms, 3.333 ms RTT -> 1.7 ms.
    assert_eq!(delay_ms_from_rtt_min_us(2_800), Some(1.4));
    assert_eq!(delay_ms_from_rtt_min_us(3_333), Some(1.7));
    assert_eq!(delay_ms_from_rtt_min_us(0), None);
}

/// AC-46 (R2-8): an automatic connect that loses the race to another phone hears `HostBusy`
/// before anything else, never a `Ping` (which the phone reads as `Connected`) followed by
/// `HostBusy`. Phone A's session start is parked in the input-sink factory, inside the window that
/// used to lie between the busy check and the registration, while phone B connects and goes live.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_automatic_connect_that_loses_the_race_hears_host_busy_before_any_other_frame() {
    let (parked_tx, parked_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let gate = StdMutex::new(Some((parked_tx, release_rx)));
    let services = Services::isolated(move || {
        let first = lock(&gate).take();
        if let Some((parked, release)) = first {
            parked.send(()).unwrap();
            // Off the worker, so the tasks queued on it keep running.
            tokio::task::block_in_place(|| release.recv_timeout(Duration::from_secs(10))).unwrap();
        }
        Box::new(RecordingSink::default())
    });
    let h = harness_with("race-busy", true, services).await;
    let phone_b = DeviceIdentity::generate("phone-b").unwrap();
    h.state
        .pin_peer(
            "phone-b".into(),
            "Phone B".into(),
            phone_b.fingerprint_sha256,
        )
        .unwrap();

    // Phone A (automatic) finishes its handshake; its session start parks.
    let (phone_a, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (mut phone_a, _writer_a) = phone_a.into_split();
    tokio::task::spawn_blocking(move || parked_rx.recv_timeout(Duration::from_secs(10)))
        .await
        .unwrap()
        .expect("phone A's session start parks");

    // Phone B (automatic) connects and goes live meanwhile.
    let (_phone_b, _) = h.connect_raw(&phone_b, true).await.unwrap();
    wait_for("phone B live", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.peer_fp == phone_b.fingerprint_sha256)
    })
    .await;
    release_tx.send(()).unwrap();

    let first = tokio::time::timeout(Duration::from_secs(5), phone_a.recv())
        .await
        .expect("phone A hears from the PC");
    assert!(
        matches!(first, Ok(ControlFrame::HostBusy { .. })),
        "phone A's first frame: {first:?}"
    );
    assert!(h
        .state
        .sessions
        .current()
        .is_some_and(|s| s.peer_fp == phone_b.fingerprint_sha256));
}

/// AC-35 (TRUTH-10, contract 7): turning remote input off with a phone connected sends
/// `HostNotice { input_block: 4 }` once, and turning it back on sends `HostNotice { input_block: 0 }`.
/// AC-45: the session is past its start-up check (a key it got was injected) before input turns
/// off, so only the settings path can send the 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn toggling_remote_input_sends_host_notice_4_once_then_0() {
    let sink = RecordingSink::default();
    let h = harness_with("remote-input-notice", true, isolated(&sink)).await;
    let (stream, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (reader, writer) = stream.into_split();
    let mut phone = Session::start(reader, writer);
    phone
        .hi
        .send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
    // Keys are handled in the session's frame loop, which starts after its own input check.
    wait_for("the key to be injected", || {
        sink.0.load(Ordering::Relaxed) > 0
    })
    .await;

    let off = SettingsPatch {
        remote_input_enabled: Some(false),
        ..Default::default()
    };
    h.state.apply_settings_patch(&off).unwrap();
    // Repeating "off" must not send a duplicate notice.
    h.state.apply_settings_patch(&off).unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), phone.incoming.recv())
        .await
        .expect("HostNotice(4) must arrive when remote input turns off")
        .expect("stream open");
    assert_eq!(
        first,
        ControlFrame::HostNotice {
            input_block: 4,
            helper_on: false,
        }
    );
    assert_eq!(h.state.snapshot().input_block, 4);

    // Turning remote input back on sends HostNotice(0) once (no second 4 in between).
    let on = SettingsPatch {
        remote_input_enabled: Some(true),
        ..Default::default()
    };
    h.state.apply_settings_patch(&on).unwrap();
    let second = tokio::time::timeout(Duration::from_secs(2), phone.incoming.recv())
        .await
        .expect("HostNotice(0) must arrive when remote input turns back on")
        .expect("stream open");
    assert_eq!(
        second,
        ControlFrame::HostNotice {
            input_block: 0,
            helper_on: false,
        }
    );
    assert_eq!(h.state.snapshot().input_block, 0);
}

/// A8, A9: with the helper's link up a session's input goes through it, the phone is told, and no
/// change of the block value takes that back, turning remote input on again included.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_uses_the_helper_and_the_phone_is_told() {
    let sink = RecordingSink::default();
    let h = harness_with("helper-session", true, isolated(&sink)).await;
    let fake = Fake::new();
    h.state.start_helper(fake.system());
    let json = serde_json::to_value(h.state.snapshot()).unwrap();
    assert_eq!(json["admin_helper"], "on", "also with no phone connected");
    assert!(json.get("admin_helper_turning_on").is_none());

    let (stream, _) = h.connect_raw(&h.phone, true).await.unwrap();
    let (reader, writer) = stream.into_split();
    let mut phone = Session::start(reader, writer);
    wait_for("the link", || h.state.helper_link().state == LinkState::Up).await;
    let key = KeyEventFrame {
        text: "a".into(),
        virtual_key: 0,
        is_down: true,
    };
    phone.hi.send(ControlFrame::KeyEvent(key)).await.unwrap();
    wait_for("the injector to get the key", || fake.injected_count() == 2).await;
    assert_eq!(sink.0.load(Ordering::Relaxed), 0, "SendInput got nothing");

    let session = h.state.sessions.current().unwrap();
    h.state
        .set_input_block(Some(&session), blocked::REMOTE_INPUT_OFF);
    let on = SettingsPatch {
        remote_input_enabled: Some(true),
        ..Default::default()
    };
    h.state.apply_settings_patch(&on).unwrap();
    for input_block in [4, 0] {
        let told = tokio::time::timeout(Duration::from_secs(2), phone.incoming.recv())
            .await
            .expect("a HostNotice")
            .expect("stream open");
        let helper_on = true;
        assert_eq!(
            told,
            ControlFrame::HostNotice {
                input_block,
                helper_on,
            }
        );
    }
}

/// A9: while the administrator step runs the window sees `working` with what was asked for, and an
/// update does not start.
#[test]
fn an_update_waits_for_the_administrator_step() {
    let dir = TempDir::new("helper-step");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    let fake = Fake::new();
    let exe = dir.0.join("synk-helper.exe");
    fs::write(&exe, "").unwrap();
    state.start_helper(HelperSystem {
        shipped_exe: exe,
        ..fake.system()
    });
    for asked in [true, false] {
        let refreshes = state.ui_refreshes.load(Ordering::Relaxed);
        let after = state.set_admin_helper(asked, |_, _| {
            assert!(state.ui_refreshes.load(Ordering::Relaxed) > refreshes);
            let json = serde_json::to_value(state.snapshot()).unwrap();
            assert_eq!(json["admin_helper"], "working");
            assert_eq!(json["admin_helper_turning_on"], asked);
            let update = state.start_update_install_with(
                || unreachable!("Synk must not exit"),
                |_| unreachable!("nothing is installed"),
            );
            assert_eq!(
                update.unwrap_err(),
                "Finish the administrator prompt first."
            );
            Elevated::Exited(0)
        });
        assert_eq!(after.unwrap().admin_helper, Some("on"));
    }
}

/// A9: without a helper (a Store build) the row is hidden and the command fails without a prompt.
/// Nothing else in a Store build looks for one either.
#[test]
fn without_a_helper_there_is_no_row_and_the_command_fails() {
    let dir = TempDir::new("no-helper");
    let state = DaemonState::with_dirs(dir.0.join("data"), dir.0.join("downloads")).unwrap();
    state.note_helper_session();
    state.reread_helper();
    let json = serde_json::to_value(state.snapshot()).unwrap();
    assert!(json.get("admin_helper").is_none());
    for enabled in [true, false] {
        let refused = state.set_admin_helper(enabled, |_, _| unreachable!("a prompt"));
        assert_eq!(
            refused.unwrap_err(),
            "This version of Synk has no admin helper."
        );
    }
    if cfg!(feature = "store") {
        assert!(HelperSystem::real().is_none());
        assert_eq!(crate::helper::installed_revision("S-1-5-18"), None);
    }
}

/// A Synk that is exiting announces itself no more, so no phone dials a PC that is about to go.
#[test]
fn an_exiting_synk_sends_no_beacon() {
    let dir = std::env::temp_dir().join(format!("synk-exit-beacon-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let state = DaemonState::with_dirs(dir.join("data"), dir.join("downloads")).unwrap();
    state.input.set_port(41722);
    assert!(server::build_beacon(&state).is_some());
    let mut exited = false;
    state.exit_with(|| {
        assert!(state.exiting.load(Ordering::Acquire), "set before the exit");
        assert!(server::build_beacon(&state).is_none());
        exited = true;
    });
    assert!(exited);
    let _ = fs::remove_dir_all(&dir);
}

/// AC-34 (TRUTH-7, contract 7): while phone A is live, the PC keeps beaconing; phone B connecting
/// with features bit 0 clear gets `HostBusy{A's name}` and is closed while A stays untouched; then
/// B connecting with bit 0 set takes over and A receives `HostBusy{B's name}` + orderly close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_host_rejects_automatic_second_phone_and_lets_user_initiated_take_over() {
    let h = harness("host-busy-takeover", true).await;
    let phone_b = DeviceIdentity::generate("phone-b").unwrap();
    h.state
        .pin_peer(
            "phone-b".into(),
            "Phone B".into(),
            phone_b.fingerprint_sha256,
        )
        .unwrap();

    // Phone A connects and goes live.
    let (mut phone_a, _) = h.connect().await.unwrap();
    wait_for("phone A live", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.peer_fp == h.phone.fingerprint_sha256)
    })
    .await;

    // The PC keeps beaconing throughout the live session (TRUTH-7).
    let beacon = server::build_beacon(&h.state).expect("PC must beacon while a session is live");
    assert_eq!(beacon.device_id, read_lock(&h.state.config).device.id);

    // Phone B connects automatically (features bit 0 clear): PC sends HostBusy{A's name}, closes
    // B, and leaves Phone A untouched.
    let info_b_auto = LocalInfo {
        device_id: "phone-b".into(),
        device_name: "Phone B".into(),
        udp_port: 0,
        features: 0,
    };
    let (stream_b1, _) = connect_as_info(
        h.addr,
        h.state.identity.fingerprint_sha256,
        &phone_b,
        true,
        &info_b_auto,
    )
    .await
    .unwrap();
    let (mut reader_b1, _writer_b1) = stream_b1.into_split();
    let frame_b1 = tokio::time::timeout(Duration::from_secs(2), reader_b1.recv())
        .await
        .expect("HostBusy frame must arrive")
        .expect("frame decoded");
    assert_eq!(
        frame_b1,
        ControlFrame::HostBusy {
            peer_name: "Test Phone".into(),
        }
    );
    let closed_b1 = tokio::time::timeout(Duration::from_secs(2), reader_b1.recv())
        .await
        .expect("PC must close B after HostBusy");
    assert!(
        matches!(closed_b1, Err(SynkError::PeerClosed)) && reader_b1.ended_cleanly(),
        "expected orderly close after HostBusy, got {closed_b1:?}"
    );
    assert_eq!(
        h.state.sessions.current().map(|s| s.peer_fp),
        Some(h.phone.fingerprint_sha256),
        "Phone A must remain live and untouched"
    );

    // Phone B connects user-initiated (features bit 0 set): B takes over and A is told it was
    // replaced (`HostBusy{Phone B}` + orderly close -> `Disconnected.code = "replaced"`).
    let info_b_user = LocalInfo {
        device_id: "phone-b".into(),
        device_name: "Phone B".into(),
        udp_port: 0,
        features: FEATURE_USER_INITIATED,
    };
    let (stream_b2, _) = connect_as_info(
        h.addr,
        h.state.identity.fingerprint_sha256,
        &phone_b,
        true,
        &info_b_user,
    )
    .await
    .unwrap();
    let (reader_b2, writer_b2) = stream_b2.into_split();
    let _session_b = Session::start(reader_b2, writer_b2);
    wait_for("phone B takes over", || {
        h.state
            .sessions
            .current()
            .is_some_and(|s| s.peer_fp == phone_b.fingerprint_sha256)
    })
    .await;

    let frame_a = tokio::time::timeout(Duration::from_secs(2), phone_a.incoming.recv())
        .await
        .expect("Phone A must receive HostBusy before close")
        .expect("HostBusy frame on Phone A");
    assert_eq!(
        frame_a,
        ControlFrame::HostBusy {
            peer_name: "Phone B".into(),
        }
    );
    let end_a = tokio::time::timeout(Duration::from_secs(2), phone_a.closed.wait())
        .await
        .expect("Phone A must close");
    assert!(
        matches!(*end_a, SessionEnd::PeerEnded),
        "expected orderly close on Phone A, got {end_a:?}"
    );
}

/// AC-38 (ENVIRONMENT-1, contract 7): Ethernet (Public) + Wi-Fi (Private); while a loopback
/// session is connected on Wi-Fi's local address, snapshot reports `category = "private"` and
/// `public_networks = ["Ethernet"]`; after disconnect, `category = "public"` and `fixable` stays
/// true if Private is missing an allow rule (and `fix_firewall` succeeds).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_session_reports_its_own_network_category_and_public_networks() {
    use super::network::{Category, Firewall, FirewallRule, LanNetwork, NetworkFacts};
    use crate::firewall::{Elevated, PROFILE_PRIVATE_AND_DOMAIN};

    let h = harness("env1-session-net", true).await;
    let wifi_ip = h.addr.ip().to_canonical();
    let eth_ip: IpAddr = "10.64.3.9".parse().unwrap();
    let rules = Arc::new(StdMutex::new(Vec::<FirewallRule>::new()));
    let rules_r = Arc::clone(&rules);
    h.state.start_network_watch(
        Arc::new(move || NetworkFacts {
            networks: Some(vec![
                LanNetwork {
                    name: "Ethernet".into(),
                    category: Category::Public,
                    addrs: vec![eth_ip],
                },
                LanNetwork {
                    name: "Wi-Fi".into(),
                    category: Category::Private,
                    addrs: vec![wifi_ip],
                },
            ]),
            firewall: Some(Firewall {
                rules: lock(&rules_r).clone(),
                on_profiles: 7,
                block_all_profiles: 0,
                managed: false,
            }),
            firewall_product: None,
            vpn: None,
        }),
        None,
    );
    h.state.reload_network();

    // Disconnected: most restrictive ("public"), Ethernet listed, fixable=true for Private.
    let before = h.state.snapshot().network;
    assert_eq!(before.category, "public");
    assert_eq!(before.public_networks, vec!["Ethernet".to_owned()]);
    assert!(before.fixable);

    // Connected over Wi-Fi (Private): category switches to "private", public_networks keeps Ethernet.
    let (phone, _) = h.connect().await.unwrap();
    wait_for("session live", || h.state.sessions.is_active()).await;
    let connected = h.state.snapshot().network;
    assert_eq!(connected.category, "private");
    assert_eq!(connected.public_networks, vec!["Ethernet".to_owned()]);
    assert!(connected.fixable);

    // Disconnected again: back to "public", fixable still true, and fix_firewall succeeds.
    phone.closed.close_orderly();
    wait_for("session gone", || !h.state.sessions.is_active()).await;
    let after_disc = h.state.snapshot().network;
    assert_eq!(after_disc.category, "public");
    assert_eq!(after_disc.public_networks, vec!["Ethernet".to_owned()]);
    assert!(after_disc.fixable);

    let exe = Path::new(r"C:\Program Files\Synk\synk-windows.exe");
    let fixed = h
        .state
        .fix_firewall(exe, |_, _| {
            lock(&rules).push(FirewallRule {
                enabled: true,
                allow: true,
                profiles: PROFILE_PRIVATE_AND_DOMAIN,
                protocol: crate::firewall::PROTOCOL_ANY,
            });
            Elevated::Exited(0)
        })
        .unwrap();
    assert_eq!(fixed.network.category, "public");
    assert!(!fixed.network.fixable);
}

mod delete;
mod files;
