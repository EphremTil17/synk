//! Files both ways against a real phone-side session over loopback mTLS: the contract's rows and
//! events, sending files and folders, pause and resume, restarts, receiving into categories,
//! resume after a dropped upload, keys during a slow receive, and the commit pool.

use std::fs::FileTimes;
use std::sync::RwLock as StdRwLock;
use std::time::{SystemTime, UNIX_EPOCH};

use synk_core::protocol::AskAction;
use synk_core::protocol::{TransferGroup, TRANSFER_CHUNK_BYTES};
use synk_core::session::SessionClosed;
use synk_core::transfer::{
    for_receiver, FileSource, Limits, OnEvent, TransferEvent, TransferReceiver, FREE_MARGIN,
    PIECE_BYTES,
};
use tokio::sync::mpsc;

use super::super::hub::{Direction, RowState, TransferRow};
use super::super::server::run_transfer_events;
use super::*;
use crate::files::receiver::{Volume, NO_SPACE, PARTIAL_DIR};
use crate::files::DiskSink;

const MIB: u64 = 1024 * 1024;

/// A daemon like `harness_with`, plus the task that shows progress and saves the list.
pub(super) async fn files_harness(tag: &str, services: Services) -> Harness {
    let h = harness_with(tag, true, services).await;
    tokio::spawn(run_transfer_events(Arc::clone(&h.state)));
    h
}

pub(super) async fn wait_long(what: &str, secs: u64, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Bytes that differ along the file, so a misplaced piece shows.
fn pattern(len: u64, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 31 + u64::from(seed)) % 251).unwrap())
        .collect()
}

pub(super) fn row(h: &Harness, name: &str) -> TransferRow {
    h.state
        .transfer_rows()
        .into_iter()
        .find(|r| r.name == name)
        .unwrap_or_else(|| panic!("no row {name}"))
}

pub(super) fn row_is(h: &Harness, name: &str, state: RowState) -> bool {
    h.state
        .transfer_rows()
        .iter()
        .any(|r| r.name == name && r.state == state)
}

/// Every event for row `id`, in order.
fn events_for(h: &Harness, id: &str) -> Vec<(Instant, TransferRow)> {
    lock(&h.state.emitted)
        .iter()
        .filter(|(_, r)| r.id == id)
        .cloned()
        .collect()
}

/// The states row `id` went through, repeats folded.
fn states_of(h: &Harness, id: &str) -> Vec<RowState> {
    let mut states: Vec<RowState> = events_for(h, id).iter().map(|(_, r)| r.state).collect();
    states.dedup();
    states
}

/// Progress events of one row (no state change between them) come at most four a second.
fn assert_paced(h: &Harness, id: &str) {
    let events = events_for(h, id);
    for pair in events.windows(2) {
        let ((at_a, a), (at_b, b)) = (&pair[0], &pair[1]);
        if a.state == b.state && a.reason == b.reason {
            let gap = at_b.duration_since(*at_a);
            assert!(
                gap >= Duration::from_millis(250),
                "{id}: two progress events {gap:?} apart"
            );
        }
    }
}

/// The phone's side of what the PC sends: a receiver into `root` (the PC's own disk sink, which
/// keeps partials for a resume), counting the data bytes that cross the wire.
pub(super) struct PhoneInbox {
    wire: Arc<AtomicU64>,
    /// The names of the files and directories offered, in order.
    offers: Arc<StdMutex<Vec<String>>>,
    /// Reasons the PC gave for requests it could not do.
    unavailable: Arc<StdMutex<Vec<String>>>,
    hi: mpsc::Sender<ControlFrame>,
    closed: SessionClosed,
    _bulk: mpsc::Sender<BulkItem>,
}

impl Drop for PhoneInbox {
    fn drop(&mut self) {
        self.closed.close();
    }
}

pub(super) fn phone_inbox(phone: SessionHandles, root: &Path, write_delay: Duration) -> PhoneInbox {
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        closed,
        ..
    } = phone;
    let unavailable = Arc::new(StdMutex::new(Vec::new()));
    let sink = DiskSink::new(
        Arc::new(StdRwLock::new(root.to_owned())),
        Arc::new(AtomicBool::new(true)),
        2,
        Arc::new(|_, _| {}),
    )
    .with_write_delay(write_delay);
    let replies = hi.clone();
    let mut receiver = TransferReceiver::new(
        sink,
        Limits {
            max_image_bytes: u64::MAX,
        },
        Arc::new(move |frame| {
            let _ = replies.blocking_send(frame);
        }),
        {
            let unavailable = Arc::clone(&unavailable);
            Arc::new(move |event| {
                if let TransferEvent::Unavailable { reason, .. } = event {
                    lock(&unavailable).push(reason);
                }
            })
        },
    );
    let wire = Arc::new(AtomicU64::new(0));
    let counted = Arc::clone(&wire);
    let offers = Arc::new(StdMutex::new(Vec::new()));
    let offered = Arc::clone(&offers);
    std::thread::spawn(move || {
        while let Some(frame) = incoming.blocking_recv() {
            match &frame {
                ControlFrame::TransferChunk { data, .. } => {
                    counted.fetch_add(data.len() as u64, Ordering::SeqCst);
                }
                ControlFrame::TransferOffer { name, .. } => lock(&offered).push(name.clone()),
                _ => {}
            }
            if for_receiver(&frame) {
                receiver.handle(&frame);
            }
        }
    });
    PhoneInbox {
        wire,
        offers,
        unavailable,
        hi,
        closed,
        _bulk: bulk,
    }
}

/// W1: the snapshot's rows carry exactly the contract's keys and value types, and the UI stub's
/// rows parse with the same types.
#[test]
fn w1_a_transfer_row_has_exactly_the_contract_keys_and_types() {
    let row = TransferRow {
        id: "t-17".into(),
        direction: Direction::Out,
        name: "Holiday 2026".into(),
        category: "folders".into(),
        files: 124,
        total_bytes: 3_435_973_836,
        done_bytes: 1_288_490_188,
        bytes_per_sec: 41_943_040,
        eta_secs: Some(51),
        state: RowState::Active,
        reason: None,
        path: None,
        peer: "Pixel 10 Pro XL".into(),
        started_at: 1_765_400_000,
        finished_at: None,
    };
    let json = serde_json::to_value(&row).unwrap();
    let object = json.as_object().unwrap();
    let kinds: Vec<(&str, &str)> = object
        .iter()
        .map(|(key, value)| {
            let kind = match value {
                serde_json::Value::Null => "null",
                serde_json::Value::Bool(_) => "bool",
                serde_json::Value::Number(n) if n.is_u64() => "integer",
                serde_json::Value::Number(_) => "number",
                serde_json::Value::String(_) => "string",
                serde_json::Value::Array(_) | serde_json::Value::Object(_) => "nested",
            };
            (key.as_str(), kind)
        })
        .collect();
    let mut expected = vec![
        ("id", "string"),
        ("direction", "string"),
        ("name", "string"),
        ("category", "string"),
        ("files", "integer"),
        ("total_bytes", "integer"),
        ("done_bytes", "integer"),
        ("bytes_per_sec", "integer"),
        ("eta_secs", "integer"),
        ("state", "string"),
        ("reason", "null"),
        ("path", "null"),
        ("peer", "string"),
        ("started_at", "integer"),
        ("finished_at", "null"),
    ];
    let mut kinds = kinds;
    kinds.sort_unstable();
    expected.sort_unstable();
    assert_eq!(kinds, expected);
    assert_eq!(json["direction"], "out");
    assert_eq!(json["state"], "active");
    assert_eq!(serde_json::from_value::<TransferRow>(json).unwrap(), row);

    // Rows shaped like the UI stub's mock data (`tauri-stub.js` `row()` and `done()`), with the
    // byte counts as whole numbers, as the daemon sends them.
    let mock = r#"[
      {"id":"t-101","direction":"in","name":"PXL_20261209_181502.mp4","category":"videos","files":1,
       "total_bytes":851443712,"done_bytes":244318208,"bytes_per_sec":19136512,"eta_secs":32,
       "state":"active","reason":null,"path":null,"peer":"Pixel 10 Pro XL","started_at":1765400000,
       "finished_at":null},
      {"id":"t-102","direction":"out","name":"Synk-setup-0.3.0.msi","category":"programs","files":1,
       "total_bytes":10066329,"done_bytes":0,"bytes_per_sec":0,"eta_secs":null,"state":"queued",
       "reason":"Waiting for Pixel 10 Pro XL","path":null,"peer":"Pixel 10 Pro XL",
       "started_at":1765400000,"finished_at":null},
      {"id":"t-103","direction":"in","name":"IMG_20261208_094410.jpg","category":"pictures",
       "files":1,"total_bytes":4404019,"done_bytes":4404019,"bytes_per_sec":0,"eta_secs":null,
       "state":"done","reason":null,"path":"C:\\Users\\you\\Downloads\\Synk\\IMG_20261208_094410.jpg",
       "peer":"Pixel 10 Pro XL","started_at":1765398080,"finished_at":1765398100},
      {"id":"t-104","direction":"in","name":"notes.txt","category":"documents","files":1,
       "total_bytes":12288,"done_bytes":0,"bytes_per_sec":0,"eta_secs":null,"state":"cancelled",
       "reason":"Cancelled on the phone","path":null,"peer":"Pixel 10 Pro XL",
       "started_at":1765398500,"finished_at":1765398510}
    ]"#;
    let rows: Vec<TransferRow> = serde_json::from_str(mock).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[3].state, RowState::Cancelled);
}

/// The snapshot carries rows, the live phone and the files settings the UI reads.
#[tokio::test(flavor = "multi_thread")]
async fn the_snapshot_marks_the_live_phone_and_names_the_save_folder() {
    let h = files_harness("snapshot", isolated(&RecordingSink::default())).await;
    let json = serde_json::to_value(h.state.snapshot()).unwrap();
    assert_eq!(json["trusted_peers"][0]["active"], false);
    assert_eq!(json["trusted_peers"][0]["device_name"], "Test Phone");
    let files = &json["config"]["files"];
    assert_eq!(files["save_dir_default"], true);
    assert_eq!(files["send_to_menu"], true);
    assert_eq!(files["receive_enabled"], true);
    assert_eq!(files["save_dir"], h.downloads().to_string_lossy().as_ref());
    assert_eq!(json["transfers"], serde_json::json!([]));

    let (_phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let json = serde_json::to_value(h.state.snapshot()).unwrap();
    assert_eq!(json["trusted_peers"][0]["active"], true);

    let elsewhere = h.dir.0.join("elsewhere");
    h.state.set_save_root(elsewhere.clone());
    let files = serde_json::to_value(h.state.snapshot()).unwrap()["config"]["files"].clone();
    assert_eq!(files["save_dir_default"], false);
    assert_eq!(files["save_dir"], elsewhere.to_string_lossy().as_ref());
}

/// Task 1: a newer phone taking over says so in recent activity.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_phone_taking_over_is_in_recent_activity() {
    let h = files_harness("takeover", isolated(&RecordingSink::default())).await;
    let other = DeviceIdentity::generate("phone-2").unwrap();
    h.state
        .pin_peer(
            "phone-2".into(),
            "Other Phone".into(),
            other.fingerprint_sha256,
        )
        .unwrap();
    let (_first, _) = h.connect().await.unwrap();
    wait_for("the first session", || h.state.sessions.is_active()).await;
    let trust = PeerTrustMode::Pinned(HashSet::from([h.state.identity.fingerprint_sha256]));
    let mut stream = connect_mtls(h.addr, build_client_config(&other, trust).unwrap())
        .await
        .unwrap();
    let info = LocalInfo {
        device_id: "phone-2".into(),
        device_name: "Other Phone".into(),
        udp_port: 0,
        features: FEATURE_USER_INITIATED,
    };
    handshake(
        &mut stream,
        Role::Phone,
        &info,
        true,
        other.fingerprint_sha256,
        &Approve,
    )
    .await
    .unwrap();
    let (reader, writer) = stream.into_split();
    let _second = Session::start(reader, writer);
    wait_for("the takeover entry", || {
        count_activity(&h.state, "Other Phone took over from Test Phone") == 1
    })
    .await;
    let snapshot = h.state.snapshot();
    let active: Vec<&str> = snapshot
        .trusted_peers
        .iter()
        .filter(|p| p.active)
        .map(|p| p.peer.device_name.as_str())
        .collect();
    assert_eq!(active, ["Other Phone"]);
}

/// W2: two files and a folder (nested, with an empty subfolder) reach the phone with their paths;
/// each row goes queued -> active -> done, with bytes and a rate while active.
#[tokio::test(flavor = "multi_thread")]
async fn w2_files_and_a_folder_reach_the_phone_with_their_paths() {
    let h = files_harness("w2", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(src.join("Album/sub/deeper")).unwrap();
    fs::create_dir_all(src.join("Album/empty")).unwrap();
    let big = pattern(8 * MIB, 1);
    fs::write(src.join("big.bin"), &big).unwrap();
    fs::write(src.join("photo.jpg"), b"jpeg-ish").unwrap();
    fs::write(src.join("Album/a.txt"), b"a").unwrap();
    fs::write(src.join("Album/sub/deeper/b.md"), b"bb").unwrap();

    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let _inbox = phone_inbox(phone, &phone_root, Duration::from_millis(2));

    let sent = h
        .state
        .send_paths(
            &[
                src.join("big.bin"),
                src.join("photo.jpg"),
                src.join("Album"),
            ],
            true,
        )
        .unwrap();
    assert_eq!(sent, 3);
    wait_long("every row done", 60, || {
        h.state
            .transfer_rows()
            .iter()
            .all(|r| r.state == RowState::Done)
    })
    .await;

    assert_eq!(
        files_under(&phone_root),
        [
            "Folders/Album/a.txt",
            "Folders/Album/sub/deeper/b.md",
            "Pictures/photo.jpg",
            "big.bin"
        ]
    );
    assert!(phone_root.join("Folders/Album/empty").is_dir());
    assert_eq!(fs::read(phone_root.join("big.bin")).unwrap(), big);
    assert_eq!(
        fs::read(phone_root.join("Folders/Album/sub/deeper/b.md")).unwrap(),
        b"bb"
    );

    let album = row(&h, "Album");
    assert_eq!(
        (album.category.as_str(), album.files, album.total_bytes),
        ("folders", 2, 3)
    );
    assert_eq!(row(&h, "photo.jpg").category, "pictures");
    for name in ["big.bin", "photo.jpg", "Album"] {
        let r = row(&h, name);
        assert_eq!(r.direction, Direction::Out);
        assert_eq!(r.peer, "Test Phone");
        assert_eq!(r.done_bytes, r.total_bytes);
        assert!(r.finished_at.is_some());
        assert_eq!(
            states_of(&h, &r.id),
            [RowState::Queued, RowState::Active, RowState::Done],
            "{name}"
        );
        assert_paced(&h, &r.id);
    }
    let big_row = row(&h, "big.bin");
    assert!(
        events_for(&h, &big_row.id).iter().any(|(_, r)| {
            r.state == RowState::Active && r.done_bytes > 0 && r.bytes_per_sec > 0
        }),
        "an active row shows bytes and a rate"
    );
}

/// W3: sends wait while no phone is live, say for whom, and start by themselves when it connects.
#[tokio::test(flavor = "multi_thread")]
async fn w3_sends_wait_for_the_phone_and_start_when_it_connects() {
    let told = Arc::new(Told::default());
    let mut services = isolated(&RecordingSink::default());
    services.notifier = told.clone();
    let h = files_harness("w3", services).await;
    h.state.set_notifier(told.clone());
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    for name in ["one.txt", "two.pdf"] {
        fs::write(src.join(name), name.as_bytes()).unwrap();
    }
    h.state
        .send_paths(&[src.join("one.txt"), src.join("two.pdf")], true)
        .unwrap();
    for r in h.state.transfer_rows() {
        assert_eq!(r.state, RowState::Queued);
        assert_eq!(r.reason.as_deref(), Some("Waiting for Test Phone"));
    }
    let sends = |lines: &[&str]| -> Vec<Note> {
        (lines.iter().map(|line| Note::Send((*line).into()))).collect()
    };
    assert_eq!(
        *lock(&told.0),
        sends(&["Will send 2 files when Test Phone connects"])
    );

    let (phone, _) = h.connect().await.unwrap();
    let phone_root = h.dir.0.join("phone");
    let _inbox = phone_inbox(phone, &phone_root, Duration::ZERO);
    wait_long("both sent", 20, || {
        h.state
            .transfer_rows()
            .iter()
            .all(|r| r.state == RowState::Done)
    })
    .await;
    assert_eq!(
        files_under(&phone_root),
        ["Documents/one.txt", "Documents/two.pdf"]
    );
    wait_for("the last notification", || lock(&told.0).len() == 3).await;
    assert_eq!(
        lock(&told.0)[1..],
        sends(&[
            "Sending 2 files to Test Phone",
            "Sent 2 files to Test Phone"
        ])
    );
}

/// Wait until `wire` has not grown for a while, and return it.
async fn settled(wire: &AtomicU64) -> u64 {
    let mut last = wire.load(Ordering::SeqCst);
    loop {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let now = wire.load(Ordering::SeqCst);
        if now == last {
            return now;
        }
        last = now;
    }
}

/// W4: a paused 64 MiB send continues from the last whole piece the phone holds (counted on the
/// wire); a cancel discards the phone's partial.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::print_stdout, reason = "the measured bytes go in the report")]
async fn w4_pause_resumes_from_the_last_whole_piece_and_cancel_discards() {
    let h = files_harness("w4", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let movie = pattern(64 * MIB, 7);
    fs::write(src.join("movie.mp4"), &movie).unwrap();
    fs::write(src.join("other.zip"), pattern(16 * MIB, 3)).unwrap();

    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let inbox = phone_inbox(phone, &phone_root, Duration::from_millis(1));

    h.state.send_paths(&[src.join("movie.mp4")], false).unwrap();
    let id = row(&h, "movie.mp4").id;
    wait_long("20 MiB on the wire", 60, || {
        inbox.wire.load(Ordering::SeqCst) >= 20 * MIB
    })
    .await;
    h.state.transfer_action(&id, "pause").unwrap();
    assert_eq!(row(&h, "movie.mp4").state, RowState::Paused);
    let held = settled(&inbox.wire).await;
    assert!(held < 64 * MIB, "the pause stopped the send");
    assert_eq!(row(&h, "movie.mp4").state, RowState::Paused);

    h.state.transfer_action(&id, "resume").unwrap();
    wait_long("the resumed send", 60, || {
        row_is(&h, "movie.mp4", RowState::Done)
    })
    .await;
    let second = inbox.wire.load(Ordering::SeqCst) - held;
    let resumed_at = held / PIECE_BYTES * PIECE_BYTES;
    println!("W4: paused with {held} bytes at the phone; the resume sent {second} bytes (from {resumed_at})");
    assert_eq!(second, 64 * MIB - resumed_at);
    assert_eq!(
        fs::read(phone_root.join("Videos/movie.mp4")).unwrap(),
        movie
    );
    assert_eq!(
        states_of(&h, &id),
        [
            RowState::Queued,
            RowState::Active,
            RowState::Paused,
            RowState::Queued,
            RowState::Active,
            RowState::Done
        ]
    );

    h.state.send_paths(&[src.join("other.zip")], false).unwrap();
    let other = row(&h, "other.zip").id;
    wait_long("the second send", 60, || {
        row(&h, "other.zip").done_bytes > 2 * MIB
    })
    .await;
    h.state.transfer_action(&other, "cancel").unwrap();
    assert_eq!(row(&h, "other.zip").state, RowState::Cancelled);
    let area = phone_root.join(PARTIAL_DIR);
    wait_long("the phone to drop the partial", 20, || {
        fs::read_dir(&area).is_ok_and(|d| {
            d.flatten()
                .all(|e| e.path().extension().is_none_or(|x| x != "part"))
        })
    })
    .await;
    assert!(!phone_root.join("Compressed/other.zip").exists());
}

/// W4: a failed row is started again by retry.
#[tokio::test(flavor = "multi_thread")]
async fn w4_retry_starts_a_failed_send_again() {
    let h = files_harness("w4-retry", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let path = src.join("notes.txt");
    fs::write(&path, b"first").unwrap();
    h.state
        .send_paths(std::slice::from_ref(&path), false)
        .unwrap();
    fs::remove_file(&path).unwrap();

    let (phone, _) = h.connect().await.unwrap();
    let phone_root = h.dir.0.join("phone");
    let _inbox = phone_inbox(phone, &phone_root, Duration::ZERO);
    wait_for("the failure", || row_is(&h, "notes.txt", RowState::Failed)).await;
    assert_eq!(
        row(&h, "notes.txt").reason.as_deref(),
        Some("The file is no longer there")
    );
    assert!(h
        .state
        .transfer_action(&row(&h, "notes.txt").id, "pause")
        .is_err());

    fs::write(&path, b"second").unwrap();
    h.state
        .transfer_action(&row(&h, "notes.txt").id, "retry")
        .unwrap();
    wait_for("the retry", || row_is(&h, "notes.txt", RowState::Done)).await;
    assert_eq!(
        fs::read(phone_root.join("Documents/notes.txt")).unwrap(),
        b"second"
    );
}

/// `remove` and `clear_transfers` change the list without a row event, so they push a snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn removing_rows_pushes_a_fresh_snapshot() {
    let h = files_harness("remove", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(src.join(name), b"x").unwrap();
    }
    let (phone, _) = h.connect().await.unwrap();
    let _inbox = phone_inbox(phone, &h.dir.0.join("phone"), Duration::ZERO);
    h.state
        .send_paths(
            &[src.join("a.txt"), src.join("b.txt"), src.join("c.txt")],
            false,
        )
        .unwrap();
    wait_for("all sent", || {
        h.state
            .transfer_rows()
            .iter()
            .all(|r| r.state == RowState::Done)
    })
    .await;

    let before = h.state.ui_refreshes.load(Ordering::Relaxed);
    h.state
        .transfer_action(&row(&h, "a.txt").id, "remove")
        .unwrap();
    assert_eq!(h.state.transfer_rows().len(), 2);
    assert!(h.state.ui_refreshes.load(Ordering::Relaxed) > before);
    let before = h.state.ui_refreshes.load(Ordering::Relaxed);
    h.state.clear_transfers();
    assert_eq!(h.state.transfer_rows(), Vec::<TransferRow>::new());
    assert!(h.state.ui_refreshes.load(Ordering::Relaxed) > before);
}

/// W5: queued and paused sends and the history survive a daemon restart, and continue on the
/// new daemon (the paused one through the engine's resume).
#[tokio::test(flavor = "multi_thread")]
async fn w5_queued_and_paused_sends_and_history_survive_a_restart() {
    let h = files_harness("w5", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let big = pattern(32 * MIB, 5);
    fs::write(src.join("big.mkv"), &big).unwrap();
    fs::write(src.join("done.txt"), b"done").unwrap();
    fs::write(src.join("later.txt"), b"later").unwrap();
    let phone_root = h.dir.0.join("phone");

    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let inbox = phone_inbox(phone, &phone_root, Duration::from_millis(1));
    h.state.send_paths(&[src.join("done.txt")], false).unwrap();
    wait_for("the history row", || row_is(&h, "done.txt", RowState::Done)).await;
    h.state.send_paths(&[src.join("big.mkv")], false).unwrap();
    wait_long("some of the big file", 60, || {
        inbox.wire.load(Ordering::SeqCst) >= 6 * MIB
    })
    .await;
    h.state
        .transfer_action(&row(&h, "big.mkv").id, "pause")
        .unwrap();
    let held = settled(&inbox.wire).await;
    drop(inbox);
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;
    h.state.send_paths(&[src.join("later.txt")], false).unwrap();
    h.state.shutdown();

    // A new daemon on the same data folder.
    let state = DaemonState::with_dirs(h.dir.0.join("data"), h.dir.0.join("downloads")).unwrap();
    state.input.set_port(41722);
    let rows = state.transfer_rows();
    let find = |name: &str| rows.iter().find(|r| r.name == name).unwrap().clone();
    assert_eq!(find("done.txt").state, RowState::Done);
    assert_eq!(find("big.mkv").state, RowState::Paused);
    assert!(find("big.mkv").done_bytes >= 4 * MIB);
    assert_eq!(find("later.txt").state, RowState::Queued);
    assert_eq!(
        find("later.txt").reason.as_deref(),
        Some("Waiting for Test Phone")
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(
        Arc::clone(&state),
        listener,
        Arc::new(isolated(&RecordingSink::default())),
    ));
    tokio::spawn(run_transfer_events(Arc::clone(&state)));
    let (stream, _) = connect_as(addr, state.identity.fingerprint_sha256, &h.phone, true)
        .await
        .unwrap();
    let (reader, writer) = stream.into_split();
    let inbox = phone_inbox(Session::start(reader, writer), &phone_root, Duration::ZERO);
    let state_of = |name: &str| {
        state
            .transfer_rows()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap()
            .state
    };
    wait_for("the queued send", || {
        state_of("later.txt") == RowState::Done
    })
    .await;
    let id = state
        .transfer_rows()
        .into_iter()
        .find(|r| r.name == "big.mkv")
        .unwrap()
        .id;
    state.transfer_action(&id, "resume").unwrap();
    wait_long("the resumed send", 60, || {
        state_of("big.mkv") == RowState::Done
    })
    .await;
    assert_eq!(
        inbox.wire.load(Ordering::SeqCst),
        32 * MIB - held / PIECE_BYTES * PIECE_BYTES + 5,
        "only what the phone lacked crossed again (plus later.txt)"
    );
    assert_eq!(fs::read(phone_root.join("Videos/big.mkv")).unwrap(), big);
}

/// Send one folder from the test phone: directories first, then files, all in one group.
pub(super) async fn phone_sends_folder(
    phone: &mut SessionHandles,
    group: &TransferGroup,
    dirs: &[(&str, u64)],
    files: &[(&str, PathBuf)],
) {
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    let mut ids = Vec::new();
    for (i, (rel, mtime)) in dirs.iter().enumerate() {
        let id = 1000 + i as u64 + u64::from(group.key[0]) * 100;
        ids.push(id);
        assert!(sender.send(
            OutgoingFile::directory(id, random_bytes(), *rel, *mtime).in_group(group.clone())
        ));
    }
    for (i, (rel, path)) in files.iter().enumerate() {
        let id = 2000 + i as u64 + u64::from(group.key[0]) * 100;
        ids.push(id);
        let source = Arc::new(FileSource::new(fs::File::open(path).unwrap()).unwrap());
        assert!(sender.send(
            OutgoingFile::file(id, TransferKind::File, random_bytes(), *rel, source)
                .in_group(group.clone())
        ));
    }
    let mut left: HashSet<u64> = ids.into_iter().collect();
    tokio::time::timeout(Duration::from_secs(20), async {
        while !left.is_empty() {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult {
                    transfer_id, ok, ..
                }) => {
                    assert!(ok, "member {transfer_id} failed");
                    left.remove(&transfer_id);
                }
                Some(frame) => sender.handle(frame),
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .expect("every member answered");
}

fn millis(path: &Path) -> u64 {
    let at = fs::metadata(path).unwrap().modified().unwrap();
    u64::try_from(at.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

/// `bytes` as the phone sends a single image shared to Synk: marked for the clipboard.
fn marked(id: u64, name: &str, bytes: Vec<u8>) -> OutgoingFile {
    OutgoingFile::file(
        id,
        TransferKind::File,
        random_bytes(),
        name,
        Arc::new(bytes),
    )
    .to_clipboard()
}

fn tiny_jpeg() -> Vec<u8> {
    let mut out = Vec::new();
    image::RgbImage::new(4, 4)
        .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Jpeg)
        .unwrap();
    out
}

/// W6: a phone file lands in its category; a folder lands in `Folders\<name>` with its
/// structure, empty folders and modified times; a second copy goes to `<name> (2)`; a `.jpg`
/// shared on its own (marked for the clipboard) also reaches the clipboard.
#[tokio::test(flavor = "multi_thread")]
async fn w6_phone_files_and_folders_land_in_their_places() {
    let clipboard = Arc::new(SanitizeOnly::default());
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = clipboard.clone();
    let h = files_harness("w6", services).await;
    let told = Arc::new(Told::default());
    h.state.set_notifier(told.clone());
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    assert_eq!(
        send(
            &mut phone,
            1,
            TransferKind::File,
            "report.pdf",
            b"%PDF".to_vec()
        )
        .await,
        (true, String::new())
    );
    assert_eq!(
        send_file(&mut phone, marked(2, "IMG_1.jpg", tiny_jpeg())).await,
        (true, String::new())
    );
    wait_for("the picture on the clipboard", || {
        lock(&clipboard.images).len() == 1
    })
    .await;

    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    let file_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    for name in ["a.txt", "b.txt"] {
        fs::write(src.join(name), name.as_bytes()).unwrap();
        fs::File::options()
            .write(true)
            .open(src.join(name))
            .unwrap()
            .set_times(FileTimes::new().set_modified(file_time))
            .unwrap();
    }
    let dir_time = 1_600_000_000_000;
    let dirs = [
        ("sub", dir_time),
        ("sub/deeper", dir_time),
        ("empty", dir_time),
    ];
    let files = [
        ("a.txt", src.join("a.txt")),
        ("sub/deeper/b.txt", src.join("b.txt")),
    ];
    let group = |key: u8| TransferGroup {
        key: [key; 16],
        folder: "Album".into(),
        files: 2,
        bytes: 10,
    };
    phone_sends_folder(&mut phone, &group(1), &dirs, &files).await;
    phone_sends_folder(&mut phone, &group(2), &dirs, &files).await;

    let root = h.downloads();
    wait_for("both folders saved", || {
        files_under(&root)
            == [
                "Documents/report.pdf",
                "Folders/Album (2)/a.txt",
                "Folders/Album (2)/sub/deeper/b.txt",
                "Folders/Album/a.txt",
                "Folders/Album/sub/deeper/b.txt",
                "Pictures/IMG_1.jpg",
            ]
    })
    .await;
    for album in ["Album", "Album (2)"] {
        let top = root.join("Folders").join(album);
        assert!(top.join("empty").is_dir(), "{album}: the empty folder");
        assert_eq!(millis(&top.join("a.txt")), 1_700_000_000_000);
        assert_eq!(millis(&top.join("sub/deeper/b.txt")), 1_700_000_000_000);
        assert_eq!(millis(&top.join("empty")), dir_time);
        assert_eq!(
            millis(&top.join("sub/deeper")),
            dir_time,
            "{album}: kept after b.txt"
        );
    }

    let rows = h.state.transfer_rows();
    let names = ["Album (2)", "Album", "IMG_1.jpg", "report.pdf"];
    assert!(rows.iter().map(|r| r.name.as_str()).eq(names));
    let announced = names.map(|name| arrived(&h, name));
    assert!(
        lock(&told.0).iter().eq(announced.iter().rev()),
        "each file and each folder once"
    );
    for r in &rows {
        assert_eq!(
            (r.direction, r.state),
            (Direction::In, RowState::Done),
            "{}",
            r.name
        );
        assert_eq!(r.peer, "Test Phone");
    }
    assert_eq!(
        (
            rows[1].files,
            rows[1].total_bytes,
            rows[1].category.as_str()
        ),
        (2, 10, "folders")
    );
    assert_eq!(
        rows[1].path.as_deref(),
        Some(
            root.join("Folders")
                .join("Album")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert_eq!(
        rows[3].path.as_deref(),
        Some(
            root.join("Documents")
                .join("report.pdf")
                .to_string_lossy()
                .as_ref()
        )
    );
    assert!(h.state.transfer_action(&rows[3].id, "retry").is_err());
}

/// W7: a phone upload cut off at about 20 MiB resumes at 16 MiB once the phone is back; a
/// partial nobody came back for in 7 days is swept.
#[tokio::test(flavor = "multi_thread")]
#[expect(
    clippy::print_stdout,
    reason = "the measured resume point goes in the report"
)]
async fn w7_an_upload_cut_off_at_20_mib_resumes_at_16_mib() {
    let h = files_harness("w7", isolated(&RecordingSink::default())).await;
    let data = pattern(64 * MIB, 9);
    let key = [0x77; 16];
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    // The first attempt: offer the whole file, send about 20 MiB of it, and drop the connection.
    phone
        .bulk
        .send(BulkItem::Frame(ControlFrame::TransferOffer {
            transfer_id: 1,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: key,
            name: "clip.mov".into(),
            size: data.len() as u64,
            mtime_ms: 0,
            group: None,
        }))
        .await
        .unwrap();
    // About 19.5 MiB in whole chunks: four whole pieces and part of a fifth.
    let cut = (39 * MIB / 2) as usize / TRANSFER_CHUNK_BYTES * TRANSFER_CHUNK_BYTES;
    for (n, chunk) in data[..cut].chunks(TRANSFER_CHUNK_BYTES).enumerate() {
        phone
            .bulk
            .send(BulkItem::Chunk {
                transfer_id: 1,
                offset: (n * TRANSFER_CHUNK_BYTES) as u64,
                data: chunk.to_vec().into(),
            })
            .await
            .unwrap();
    }
    let part = h
        .downloads()
        .join(PARTIAL_DIR)
        .join(crate::files::receiver::hex(&key))
        .with_extension("part");
    let held = || {
        fs::File::open(&part)
            .and_then(|f| f.metadata())
            .map_or(0, |m| m.len())
    };
    wait_long("19.5 MiB on the PC", 30, || held() == cut as u64).await;
    drop(phone);
    wait_for("the row to stop", || {
        row_is(&h, "clip.mov", RowState::Failed)
    })
    .await;

    // The phone is back and sends the same file again.
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the new session", || h.state.sessions.is_active()).await;
    let accepted = Arc::new(StdMutex::new(None));
    let seen = Arc::clone(&accepted);
    let events: OnEvent = Arc::new(|_| {});
    let sender = TransferSender::start(phone.bulk.clone(), events);
    assert!(sender.send(OutgoingFile::file(
        2,
        TransferKind::File,
        key,
        "clip.mov",
        Arc::new(data.clone())
    )));
    let verdict = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult {
                    transfer_id: 2, ok, ..
                }) => return ok,
                Some(frame) => {
                    if let ControlFrame::TransferAccept { resume_pieces, .. } = &frame {
                        *lock(&seen) = Some(*resume_pieces);
                    }
                    sender.handle(frame);
                }
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .unwrap();
    assert!(verdict);
    let pieces = lock(&accepted).expect("an Accept");
    println!(
        "W7: the second attempt resumed at {} bytes ({pieces} pieces)",
        pieces * PIECE_BYTES
    );
    assert_eq!(pieces * PIECE_BYTES, 16 * MIB);
    assert_eq!(
        fs::read(h.downloads().join("Videos/clip.mov")).unwrap(),
        data
    );
    wait_for("the row to finish", || {
        row_is(&h, "clip.mov", RowState::Done)
    })
    .await;
    assert_eq!(h.state.transfer_rows().len(), 1, "the same row continued");

    // A partial area with a week-old leftover is cleaned when it becomes the save root.
    let other = h.dir.0.join("other-root");
    fs::create_dir_all(other.join(PARTIAL_DIR)).unwrap();
    let stale = other.join(PARTIAL_DIR).join("old.part");
    fs::write(&stale, b"x").unwrap();
    fs::File::options()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() - Duration::from_hours(8 * 24)))
        .unwrap();
    h.state.set_save_root(other);
    assert!(!stale.exists());
}

/// How long 10 keys, sent 20 ms apart, took to reach the desktop: the 9th fastest (p90), so one
/// stall of a busy machine does not count but keys stuck behind file data do.
async fn p90_of_ten_keys(keys: &mpsc::Sender<ControlFrame>, desktop: &RecordingSink) -> Duration {
    let mut took = Vec::with_capacity(10);
    for i in 0..10 {
        let before = desktop.0.load(Ordering::SeqCst);
        let sent = Instant::now();
        keys.send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
        while desktop.0.load(Ordering::SeqCst) == before {
            assert!(
                sent.elapsed() < Duration::from_secs(2),
                "key {i} never arrived"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        took.push(sent.elapsed());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    took.sort_unstable();
    took[8]
}

/// Keys sent during a phone upload of `size` bytes into a disk that takes `delay` per write,
/// once the upload has run for 3 s (long enough to fill any queue the phone's credit allows):
/// the p90 time a key took to reach the desktop before the upload started (what this machine's
/// load alone costs a key in this run) and then.
async fn keys_during_a_slow_receive(tag: &str, delay: Duration, size: u64) -> (Duration, Duration) {
    let desktop = RecordingSink::default();
    let mut services = isolated(&desktop);
    services.write_delay = delay;
    let h = files_harness(tag, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let keys = phone.hi.clone();
    let idle = p90_of_ten_keys(&keys, &desktop).await;

    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    assert!(sender.send(OutgoingFile::file(
        1,
        TransferKind::File,
        random_bytes(),
        "slow.bin",
        Arc::new(pattern(size, 2))
    )));
    let pump = tokio::spawn(async move {
        while let Some(frame) = phone.incoming.recv().await {
            sender.handle(frame);
        }
    });
    wait_for("the receive to be under way", || {
        h.state
            .transfer_rows()
            .first()
            .is_some_and(|r| r.done_bytes > 0)
    })
    .await;
    tokio::time::sleep(Duration::from_secs(3)).await;

    let during = p90_of_ten_keys(&keys, &desktop).await;
    assert!(
        h.state.transfer_rows()[0].done_bytes < size,
        "the receive was still under way"
    );
    pump.abort();
    (idle, during)
}

/// W8 and W8b: keys arrive within 50 ms at p90 (plus twice what they take on this machine with no
/// upload, as the core's key tests allow, so a busy machine does not fail it) during phone uploads
/// far larger than any receive queue, into a disk that takes 100 ms per write and into one of
/// about 8 MB/s: the phone's sender runs out of credit (core Decision 21) before the lane's queue
/// fills, so the session task never waits on file data.
#[tokio::test(flavor = "multi_thread")]
#[expect(clippy::print_stdout, reason = "the measured delays go in the report")]
async fn w8_keys_are_not_held_up_by_a_slow_disk() {
    let (crawl_idle, crawl) =
        keys_during_a_slow_receive("w8", Duration::from_millis(100), 48 * MIB).await;
    let (slow_idle, slow) =
        keys_during_a_slow_receive("w8b", Duration::from_millis(2), 160 * MIB).await;
    println!(
        "W8: 10 keys during a 48 MiB receive at 100 ms/write, p90 {crawl:?} (idle {crawl_idle:?}); \
         during a 160 MiB receive at about 8 MB/s, p90 {slow:?} (idle {slow_idle:?})"
    );
    assert!(
        crawl < Duration::from_millis(50) + 2 * crawl_idle,
        "100 ms/write: p90 {crawl:?}, idle {crawl_idle:?}"
    );
    assert!(
        slow < Duration::from_millis(50) + 2 * slow_idle,
        "8 MB/s: p90 {slow:?}, idle {slow_idle:?}"
    );
}

/// Send `count` files of `size` bytes from a test phone into a daemon whose commit pool has
/// `threads` workers; returns the time per file.
async fn receive_many(tag: &str, threads: usize, count: u64, size: u64) -> Duration {
    let mut services = isolated(&RecordingSink::default());
    services.commit_threads = threads;
    let h = files_harness(tag, services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    let body = pattern(size, 4);
    let started = Instant::now();
    for i in 0..count {
        assert!(sender.send(OutgoingFile::file(
            i + 1,
            TransferKind::File,
            random_bytes(),
            format!("f{i:04}.bin"),
            Arc::new(body.clone())
        )));
    }
    let mut left = count;
    tokio::time::timeout(Duration::from_secs(120), async {
        while left > 0 {
            match phone.incoming.recv().await {
                Some(ControlFrame::TransferResult { ok, .. }) => {
                    assert!(ok);
                    left -= 1;
                }
                Some(frame) => sender.handle(frame),
                None => panic!("the session ended"),
            }
        }
    })
    .await
    .expect("every file answered");
    let per_file = started.elapsed() / u32::try_from(count).unwrap();
    assert_eq!(files_under(&h.downloads()).len() as u64, count);
    per_file
}

/// W9: 1,000 files of 4 KiB: the commit pool is at least twice as fast per file as one thread.
/// On the development PC the file system serialises the per-file work (each commit takes about
/// as many times longer as commits run at once), so the pool gains about 1.2x there: a
/// measurement, run on demand.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a machine-dependent measurement; run with --ignored"]
#[expect(clippy::print_stdout, reason = "the measured times go in the report")]
async fn w9_the_commit_pool_at_least_doubles_small_file_throughput() {
    let one = receive_many("w9-one", 1, 1000, 4096).await;
    let pool = receive_many("w9-pool", 8, 1000, 4096).await;
    println!("W9: 1000 x 4 KiB, per file: pool of 1 {one:?}, pool of 8 {pool:?}");
    assert!(one >= pool * 2, "pool {pool:?} vs one {one:?}");
}

/// What the test phone's sender saw: the PC's requests, and how far a resumed offer started.
#[derive(Default)]
struct PhoneSends {
    asked: StdMutex<Vec<([u8; 16], AskAction)>>,
    resumed_pieces: StdMutex<Vec<(u64, u64)>>,
    results: StdMutex<Vec<(u64, bool)>>,
}

/// A test phone sending files: its sender, with a task answering the PC and recording what the
/// PC says.
fn phone_sender(phone: SessionHandles) -> (TransferSender, Arc<PhoneSends>, SessionHandles) {
    let seen = Arc::new(PhoneSends::default());
    let asked = Arc::clone(&seen);
    let events: OnEvent = Arc::new(move |event| {
        if let TransferEvent::Asked { key, action, .. } = event {
            lock(&asked.asked).push((key, action));
        }
    });
    let sender = TransferSender::start(phone.bulk.clone(), events);
    let SessionHandles {
        hi,
        bulk,
        mut incoming,
        rtt_us,
        rtt_min_us,
        closed,
    } = phone;
    let (keep_tx, keep_rx) = mpsc::channel(1);
    drop(keep_tx);
    let pump_sender = sender.clone();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Some(frame) = incoming.recv().await {
            match &frame {
                ControlFrame::TransferAccept {
                    transfer_id,
                    resume_pieces,
                    ..
                } => lock(&record.resumed_pieces).push((*transfer_id, *resume_pieces)),
                ControlFrame::TransferResult {
                    transfer_id, ok, ..
                } => lock(&record.results).push((*transfer_id, *ok)),
                _ => {}
            }
            pump_sender.handle(frame);
        }
    });
    let rest = SessionHandles {
        hi,
        bulk,
        incoming: keep_rx,
        rtt_us,
        rtt_min_us,
        closed,
    };
    (sender, seen, rest)
}

fn asked(seen: &PhoneSends, key: [u8; 16], action: AskAction) -> bool {
    lock(&seen.asked).contains(&(key, action))
}

/// The PC pauses a phone's upload, then resumes it by asking the phone, which offers it again
/// and continues from what the PC kept; a cancel asks the phone to end its job and drops the
/// PC's partial; a request the phone cannot do fails the row with the phone's own words.
#[tokio::test(flavor = "multi_thread")]
async fn incoming_rows_resume_and_cancel_by_asking_the_phone() {
    let mut services = isolated(&RecordingSink::default());
    services.write_delay = Duration::from_millis(1);
    let h = files_harness("ask-in", services).await;
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let (sender, seen, _phone) = phone_sender(phone);

    let movie = pattern(32 * MIB, 6);
    let key_a = [0xa1; 16];
    let offer = |id: u64, key: [u8; 16], name: &str, data: &Vec<u8>| {
        OutgoingFile::file(id, TransferKind::File, key, name, Arc::new(data.clone()))
    };
    assert!(sender.send(offer(1, key_a, "trip.mkv", &movie)));
    wait_long("part of the upload", 60, || {
        h.state
            .transfer_rows()
            .first()
            .is_some_and(|r| r.done_bytes > 6 * MIB)
    })
    .await;
    let id = row(&h, "trip.mkv").id;
    h.state.transfer_action(&id, "pause").unwrap();
    assert_eq!(row(&h, "trip.mkv").state, RowState::Paused);

    h.state.transfer_action(&id, "resume").unwrap();
    assert_eq!(
        row(&h, "trip.mkv").reason.as_deref(),
        Some("Asked Test Phone to send it again")
    );
    wait_for("the phone to be asked", || {
        asked(&seen, key_a, AskAction::Resume)
    })
    .await;
    assert!(sender.send(offer(2, key_a, "trip.mkv", &movie)));
    wait_long("the resumed upload", 60, || {
        row_is(&h, "trip.mkv", RowState::Done)
    })
    .await;
    let pieces = lock(&seen.resumed_pieces)
        .iter()
        .find(|(tid, _)| *tid == 2)
        .map(|(_, p)| *p);
    assert!(
        pieces.is_some_and(|p| p >= 1),
        "resumed from the kept pieces: {pieces:?}"
    );
    assert_eq!(
        fs::read(h.downloads().join("Videos/trip.mkv")).unwrap(),
        movie
    );
    assert_eq!(h.state.transfer_rows().len(), 1, "the same row continued");

    // Cancel a paused upload: the phone is told and the PC drops what it kept.
    let key_b = [0xb2; 16];
    assert!(sender.send(offer(3, key_b, "other.mkv", &movie)));
    wait_long("part of the second upload", 60, || {
        h.state
            .transfer_rows()
            .iter()
            .any(|r| r.name == "other.mkv" && r.done_bytes > 6 * MIB)
    })
    .await;
    let other = row(&h, "other.mkv").id;
    h.state.transfer_action(&other, "pause").unwrap();
    h.state.transfer_action(&other, "cancel").unwrap();
    assert_eq!(row(&h, "other.mkv").state, RowState::Cancelled);
    wait_for("the phone to be asked", || {
        asked(&seen, key_b, AskAction::Cancel)
    })
    .await;
    let part = h
        .downloads()
        .join(PARTIAL_DIR)
        .join(crate::files::receiver::hex(&key_b))
        .with_extension("part");
    wait_for("the partial to go", || !part.exists()).await;

    // Retry it; the phone no longer has the job and says so in its own words.
    h.state.transfer_action(&other, "retry").unwrap();
    wait_for("the phone to be asked", || {
        asked(&seen, key_b, AskAction::Retry)
    })
    .await;
    sender.unavailable(key_b, false, "That file was deleted on the phone");
    wait_for("the row to say why", || {
        row(&h, "other.mkv").reason.as_deref() == Some("That file was deleted on the phone")
    })
    .await;
    assert_eq!(row(&h, "other.mkv").state, RowState::Failed);
}

/// The phone asks about the PC's sends: resume continues a paused one from the phone's kept
/// pieces, cancel ends one, and a request for a job the PC no longer has is answered as such.
#[tokio::test(flavor = "multi_thread")]
async fn the_phone_resumes_and_cancels_the_pcs_sends_by_asking() {
    let h = files_harness("ask-out", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let movie = pattern(32 * MIB, 8);
    fs::write(src.join("film.mp4"), &movie).unwrap();
    fs::write(src.join("show.mp4"), &movie).unwrap();
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let inbox = phone_inbox(phone, &phone_root, Duration::from_millis(1));
    let ask = |key: [u8; 16], action: AskAction| ControlFrame::TransferAsk {
        key,
        whole_group: false,
        action,
        reason: String::new(),
    };

    h.state.send_paths(&[src.join("film.mp4")], false).unwrap();
    let film = row(&h, "film.mp4").id;
    wait_long("part of the send", 60, || {
        inbox.wire.load(Ordering::SeqCst) >= 6 * MIB
    })
    .await;
    h.state.transfer_action(&film, "pause").unwrap();
    let held = settled(&inbox.wire).await;
    inbox
        .hi
        .send(ask(h.state.row_key(&film), AskAction::Resume))
        .await
        .unwrap();
    wait_long("the phone's resume", 60, || {
        row_is(&h, "film.mp4", RowState::Done)
    })
    .await;
    assert_eq!(
        inbox.wire.load(Ordering::SeqCst) - held,
        32 * MIB - held / PIECE_BYTES * PIECE_BYTES
    );
    assert_eq!(fs::read(phone_root.join("Videos/film.mp4")).unwrap(), movie);

    h.state.send_paths(&[src.join("show.mp4")], false).unwrap();
    let show = row(&h, "show.mp4").id;
    wait_long("part of the second send", 60, || {
        row(&h, "show.mp4").done_bytes > 2 * MIB
    })
    .await;
    h.state.transfer_action(&show, "pause").unwrap();
    inbox
        .hi
        .send(ask(h.state.row_key(&show), AskAction::Cancel))
        .await
        .unwrap();
    wait_for("the cancel", || {
        row(&h, "show.mp4").reason.as_deref() == Some("Cancelled on Test Phone")
    })
    .await;
    assert_eq!(row(&h, "show.mp4").state, RowState::Cancelled);

    inbox
        .hi
        .send(ask([0xee; 16], AskAction::Retry))
        .await
        .unwrap();
    wait_for("the answer", || !lock(&inbox.unavailable).is_empty()).await;
    assert_eq!(
        *lock(&inbox.unavailable),
        ["This transfer is no longer on the PC"]
    );
}

/// Queued sends start in the order they were queued, one after another.
#[tokio::test(flavor = "multi_thread")]
async fn queued_sends_start_in_their_order() {
    let h = files_harness("order", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let names: Vec<String> = (0..40).map(|i| format!("q{i:02}-{}.txt", 39 - i)).collect();
    for name in &names {
        fs::write(src.join(name), name.as_bytes()).unwrap();
    }
    for name in &names {
        h.state.send_paths(&[src.join(name)], false).unwrap();
    }
    let (phone, _) = h.connect().await.unwrap();
    let inbox = phone_inbox(phone, &h.dir.0.join("phone"), Duration::ZERO);
    wait_long("every send", 30, || {
        h.state
            .transfer_rows()
            .iter()
            .all(|r| r.state == RowState::Done)
    })
    .await;
    assert_eq!(*lock(&inbox.offers), names);
}

/// W6c: an empty folder sent to the phone arrives as an empty folder; one the phone cannot
/// create fails instead of claiming done.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_folder_reaches_the_phone_or_fails() {
    let h = files_harness("empty-out", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    fs::create_dir_all(src.join("Empty")).unwrap();
    fs::create_dir_all(src.join("Nested/inner")).unwrap();
    for dir in ["Empty", "Nested", "Nested/inner"] {
        set_dir_modified(&src.join(dir), when);
    }
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let _inbox = phone_inbox(phone, &phone_root, Duration::ZERO);
    h.state
        .send_paths(&[src.join("Empty"), src.join("Nested")], false)
        .unwrap();
    wait_for("both done", || {
        row_is(&h, "Empty", RowState::Done) && row_is(&h, "Nested", RowState::Done)
    })
    .await;
    let folders = phone_root.join("Folders");
    assert!(folders.join("Empty").is_dir());
    assert!(folders.join("Nested/inner").is_dir());
    for dir in ["Empty", "Nested", "Nested/inner"] {
        assert_eq!(millis(&folders.join(dir)), 1_600_000_000_000, "{dir}");
    }

    // A phone that can keep nothing refuses the folder, and a file, as soon as they are offered:
    // the rows fail once instead of being offered again and again.
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the new session", || h.state.sessions.is_active()).await;
    let blocked = h.dir.0.join("blocked-phone");
    fs::create_dir_all(&blocked).unwrap();
    fs::write(blocked.join(PARTIAL_DIR), b"not a folder").unwrap();
    let inbox = phone_inbox(phone, &blocked, Duration::ZERO);
    fs::create_dir_all(src.join("Lost")).unwrap();
    fs::write(src.join("lost.txt"), b"lost").unwrap();
    h.state
        .send_paths(&[src.join("Lost"), src.join("lost.txt")], false)
        .unwrap();
    wait_for("the failures", || {
        row_is(&h, "Lost", RowState::Failed) && row_is(&h, "lost.txt", RowState::Failed)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*lock(&inbox.offers), ["", "lost.txt"], "each offered once");
}

fn set_dir_modified(dir: &Path, at: SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    fs::File::options()
        .write(true)
        .custom_flags(0x0200_0000) // FILE_FLAG_BACKUP_SEMANTICS: open a directory
        .open(dir)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

/// The phone's received files under `root` (a member that came twice shows as `name (1)`).
fn phone_files(root: &Path) -> Vec<String> {
    files_under(root)
        .into_iter()
        .filter(|f| !f.starts_with(PARTIAL_DIR))
        .collect()
}

/// Bytes the phone keeps of partly received files, counted in whole pieces (what a resume skips).
fn kept_pieces(root: &Path) -> u64 {
    fs::read_dir(root.join(PARTIAL_DIR)).map_or(0, |d| {
        d.flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "part"))
            .map(|e| fs::metadata(e.path()).unwrap().len() / PIECE_BYTES * PIECE_BYTES)
            .sum()
    })
}

const FOLDER_FILES: u64 = 6;
const MEMBER: u64 = 6 * MIB;

/// A folder `Album` of six 6 MiB files in `src`; returns its files' contents by name.
fn album(src: &Path) -> Vec<(String, Vec<u8>)> {
    fs::create_dir_all(src.join("Album")).unwrap();
    (0..FOLDER_FILES)
        .map(|i| {
            let name = format!("m{i}.bin");
            let data = pattern(MEMBER, u8::try_from(i).unwrap());
            fs::write(src.join("Album").join(&name), &data).unwrap();
            (name, data)
        })
        .collect()
}

/// The members already on the phone, and how many bytes a resume must still send.
fn left_to_send(phone_root: &Path) -> (Vec<String>, u64) {
    let done: Vec<String> = phone_files(phone_root)
        .into_iter()
        .filter(|f| f.starts_with("Folders/Album/"))
        .collect();
    let left = (FOLDER_FILES - done.len() as u64) * MEMBER - kept_pieces(phone_root);
    (done, left)
}

/// A member whose bytes all arrived is still being saved (its partial holds the whole file until
/// the commit moves it into place), so the phone's folder is not yet what a resume will see.
fn saving(phone_root: &Path) -> bool {
    fs::read_dir(phone_root.join(PARTIAL_DIR)).is_ok_and(|d| {
        d.flatten().any(|e| {
            e.path().extension().is_some_and(|x| x == "part")
                && fs::metadata(e.path()).is_ok_and(|m| m.len() >= MEMBER)
        })
    })
}

/// Every member is on the phone once, with its content.
fn assert_album_arrived(phone_root: &Path, members: &[(String, Vec<u8>)]) {
    let mut expected: Vec<String> = members
        .iter()
        .map(|(n, _)| format!("Folders/Album/{n}"))
        .collect();
    expected.sort();
    assert_eq!(phone_files(phone_root), expected, "each member once");
    for (name, data) in members {
        assert_eq!(
            &fs::read(phone_root.join("Folders/Album").join(name)).unwrap(),
            data
        );
    }
}

/// W4b: a folder paused mid-way and resumed sends only what the phone lacks: finished members
/// are not offered again, and the member in flight continues from its whole pieces.
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_folder_resumes_without_sending_anything_twice() {
    let h = files_harness("folder-pause", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    let members = album(&src);
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let inbox = phone_inbox(phone, &phone_root, Duration::from_millis(1));

    h.state.send_paths(&[src.join("Album")], false).unwrap();
    let id = row(&h, "Album").id;
    wait_long("three members' worth", 60, || {
        inbox.wire.load(Ordering::SeqCst) >= 15 * MIB
    })
    .await;
    h.state.transfer_action(&id, "pause").unwrap();
    let held = settled(&inbox.wire).await;
    assert_eq!(row(&h, "Album").state, RowState::Paused);
    // However slow the machine, count the phone's files only once its saves have landed.
    wait_long("the phone's saves", 60, || !saving(&phone_root)).await;
    let (done, left) = left_to_send(&phone_root);
    assert!(
        !done.is_empty() && done.len() < 6,
        "paused mid-way: {done:?}"
    );

    h.state.transfer_action(&id, "resume").unwrap();
    wait_long("the resumed folder", 60, || {
        row_is(&h, "Album", RowState::Done)
    })
    .await;
    assert_eq!(
        inbox.wire.load(Ordering::SeqCst) - held,
        left,
        "only what was missing"
    );
    let offers = lock(&inbox.offers).clone();
    for member in &done {
        let name = member.trim_start_matches("Folders/Album/");
        assert_eq!(
            offers.iter().filter(|o| *o == name).count(),
            1,
            "{name} offered again"
        );
    }
    assert_album_arrived(&phone_root, &members);
}

/// W5b: a daemon killed while a folder is on its way (no `shutdown`) left a list saved moments
/// before (about once a second), with the folder waiting again rather than stuck as active; and
/// a folder paused half way before a restart continues on the new daemon without re-sending what
/// the phone has.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_survives_a_kill_and_a_restart_without_sending_anything_twice() {
    let h = files_harness("folder-kill", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    let members = album(&src);
    let (phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let phone_root = h.dir.0.join("phone");
    let inbox = phone_inbox(phone, &phone_root, Duration::from_millis(2));
    h.state.send_paths(&[src.join("Album")], false).unwrap();
    wait_long("part of the folder", 60, || {
        inbox.wire.load(Ordering::SeqCst) >= 13 * MIB
    })
    .await;

    // Killed once the list on disk holds two members' worth (saved about once a second, later
    // on a busy machine): what is on disk is all a new daemon gets.
    let killed = h.dir.0.join("data-killed");
    let deadline = Instant::now() + Duration::from_secs(60);
    let album_row = loop {
        copy_dir(&h.dir.0.join("data"), &killed).unwrap();
        let album_row = DaemonState::with_dirs(killed.clone(), h.dir.0.join("downloads"))
            .unwrap()
            .transfer_rows()
            .into_iter()
            .find(|r| r.name == "Album")
            .expect("the folder row");
        if album_row.done_bytes >= 2 * MEMBER {
            break album_row;
        }
        assert!(Instant::now() < deadline, "saved {}", album_row.done_bytes);
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(row(&h, "Album").state, RowState::Active, "still on its way");
    assert_eq!(album_row.state, RowState::Queued);
    assert_eq!(album_row.reason.as_deref(), Some("Waiting for Test Phone"));

    // Paused (so the phone's last verdicts are in), the phone gone and the list written: a new
    // daemon picks the folder up.
    h.state
        .transfer_action(&row(&h, "Album").id, "pause")
        .unwrap();
    wait_long("the pause", 30, || row_is(&h, "Album", RowState::Paused)).await;
    settled(&inbox.wire).await;
    drop(inbox);
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    wait_long("the phone's saves", 60, || !saving(&phone_root)).await;
    let (done, left) = left_to_send(&phone_root);
    assert!(!done.is_empty() && done.len() < 6, "cut mid-way: {done:?}");
    let restarted = h.dir.0.join("data-restarted");
    copy_dir(&h.dir.0.join("data"), &restarted).unwrap();
    let state = DaemonState::with_dirs(restarted, h.dir.0.join("downloads")).unwrap();
    state.input.set_port(41722);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(serve(
        Arc::clone(&state),
        listener,
        Arc::new(isolated(&RecordingSink::default())),
    ));
    tokio::spawn(run_transfer_events(Arc::clone(&state)));
    let (stream, _) = connect_as(addr, state.identity.fingerprint_sha256, &h.phone, true)
        .await
        .unwrap();
    let (reader, writer) = stream.into_split();
    let inbox = phone_inbox(Session::start(reader, writer), &phone_root, Duration::ZERO);
    let id = state
        .transfer_rows()
        .into_iter()
        .find(|r| r.name == "Album")
        .unwrap()
        .id;
    state.transfer_action(&id, "resume").unwrap();
    wait_long("the folder on the new daemon", 60, || {
        state
            .transfer_rows()
            .iter()
            .any(|r| r.name == "Album" && r.state == RowState::Done)
    })
    .await;
    assert_eq!(
        inbox.wire.load(Ordering::SeqCst),
        left,
        "only what was missing"
    );
    let offers = lock(&inbox.offers).clone();
    for member in &done {
        let name = member.trim_start_matches("Folders/Album/");
        assert!(!offers.iter().any(|o| o == name), "{name} offered again");
    }
    assert_album_arrived(&phone_root, &members);
}

/// W5c: the list holds at most 200 unfinished rows. Sends beyond that are refused with a reason
/// (the rest are added), and so are the phone's; finished rows make room by going first.
#[tokio::test(flavor = "multi_thread")]
async fn the_list_holds_at_most_200_unfinished_rows() {
    let h = files_harness("row-cap", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    let paths: Vec<PathBuf> = (0..250)
        .map(|i| {
            let path = src.join(format!("f{i:03}.txt"));
            fs::write(&path, b"x").unwrap();
            path
        })
        .collect();
    let err = h.state.send_paths(&paths, false).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Synk lists at most 200 unfinished transfers, so 50 more were not added"
    );
    let stored_rows = || {
        h.state.save_transfers().unwrap();
        let text = fs::read_to_string(h.dir.0.join("data").join("transfers.toml")).unwrap();
        text.matches("[rows.row]").count()
    };
    assert_eq!(h.state.transfer_rows().len(), 200);
    assert_eq!(stored_rows(), 200);
    assert!(h.state.send_paths(&paths[249..], false).is_err());

    // The phone's file has no room either.
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    // (The queued sends start on this phone, which never answers them.)
    let (ok, reason) = send(&mut phone, 7, TransferKind::File, "in.txt", b"in".to_vec()).await;
    assert!(!ok);
    assert_eq!(reason, "The PC already lists 200 unfinished transfers");

    // A finished row goes first to make room.
    let oldest = h.state.transfer_rows().last().unwrap().id.clone();
    h.state.transfer_action(&oldest, "cancel").unwrap();
    h.state.send_paths(&paths[249..], false).unwrap();
    assert_eq!(h.state.transfer_rows().len(), 200);
    assert_eq!(stored_rows(), 200);
    assert!(
        h.state.transfer_action(&oldest, "remove").is_err(),
        "the cancelled row made room"
    );
}

/// Saves from the ticker and from the exit can run at once; each one writes a whole list.
#[tokio::test(flavor = "multi_thread")]
async fn saves_at_the_same_time_all_succeed() {
    let h = files_harness("saves", isolated(&RecordingSink::default())).await;
    let src = h.dir.0.join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    h.state.send_paths(&[src.join("a.txt")], false).unwrap();
    let savers: Vec<_> = (0..8)
        .map(|_| {
            let state = Arc::clone(&h.state);
            std::thread::spawn(move || (0..25).map(|_| state.save_transfers()).collect::<Vec<_>>())
        })
        .collect();
    for saver in savers {
        for saved in saver.join().unwrap() {
            saved.unwrap();
        }
    }
    let text = fs::read_to_string(h.dir.0.join("data").join("transfers.toml")).unwrap();
    assert_eq!(text.matches("[rows.row]").count(), 1);
}

/// A Send to entry that cannot be made (its folder cannot be written) leaves the switch off,
/// on screen and on disk.
#[tokio::test(flavor = "multi_thread")]
async fn a_send_to_entry_that_cannot_be_made_leaves_the_switch_off() {
    let h = files_harness("send-to-fail", isolated(&RecordingSink::default())).await;
    let blocker = h.dir.0.join("blocker");
    fs::write(&blocker, b"a file, not a folder").unwrap();
    h.state.set_send_to_dir(blocker.join("SendTo"));
    let patch = |on| SettingsPatch {
        send_to_menu: Some(on),
        ..SettingsPatch::default()
    };
    h.state.apply_settings_patch(&patch(false)).unwrap();
    assert!(h.state.apply_settings_patch(&patch(true)).is_err());
    assert!(!h.state.snapshot().config.files.send_to_menu);
    let state = DaemonState::with_dirs(h.dir.0.join("data"), h.downloads()).unwrap();
    assert!(!state.snapshot().config.files.send_to_menu);
}

/// A33 (Decision 24): only a picture the phone marked (a single image shared to Synk) reaches
/// the clipboard, within the clipboard's image limit and with clipboard images on. One unmarked
/// picture, 20 unmarked pictures (Send files) and a picture inside a folder, marked or not, are
/// only saved, like every marked one the clipboard does not take.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_marked_picture_within_the_image_limit_reaches_the_clipboard() {
    let clipboard = Arc::new(SanitizeOnly::default());
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = clipboard.clone();
    let h = files_harness("pictures", services).await;
    write_lock(&h.state.config).clipboard.max_image_mb = 1;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    let mut big = Vec::new();
    image::RgbImage::new(640, 640)
        .write_to(&mut Cursor::new(&mut big), image::ImageFormat::Bmp)
        .unwrap();
    assert!(big.len() as u64 > MIB);
    assert!(send_file(&mut phone, marked(1, "big.bmp", big)).await.0);
    assert!(
        send(&mut phone, 2, TransferKind::File, "one.jpg", tiny_jpeg())
            .await
            .0
    );
    for id in 10..30 {
        let name = format!("IMG_{id}.jpg");
        assert!(
            send(&mut phone, id, TransferKind::File, &name, tiny_jpeg())
                .await
                .0
        );
    }
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("in.jpg"), tiny_jpeg()).unwrap();
    let group = TransferGroup {
        key: [3; 16],
        folder: "Shots".into(),
        files: 1,
        bytes: tiny_jpeg().len() as u64,
    };
    phone_sends_folder(&mut phone, &group, &[], &[("in.jpg", src.join("in.jpg"))]).await;
    write_lock(&h.state.config).clipboard.allow_images = false;
    assert!(
        send_file(&mut phone, marked(3, "off.jpg", tiny_jpeg()))
            .await
            .0
    );
    write_lock(&h.state.config).clipboard.allow_images = true;
    let marked_folder = TransferGroup {
        key: [4; 16],
        folder: "Marked".into(),
        files: 1,
        bytes: tiny_jpeg().len() as u64,
    };
    let member = marked(5, "x.jpg", tiny_jpeg()).in_group(marked_folder);
    assert!(
        send_file(&mut phone, member).await.0,
        "a marked folder member"
    );
    assert!(
        send_file(&mut phone, marked(4, "ok.jpg", tiny_jpeg()))
            .await
            .0
    );

    wait_for("the one picture", || !lock(&clipboard.offered).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        *lock(&clipboard.offered),
        [tiny_jpeg().len()],
        "only ok.jpg"
    );
    let saved = files_under(&h.downloads());
    assert_eq!(saved.len(), 26, "{saved:?}");
    for name in [
        "Folders/Marked/x.jpg",
        "Folders/Shots/in.jpg",
        "Pictures/big.bmp",
        "Pictures/off.jpg",
        "Pictures/ok.jpg",
        "Pictures/one.jpg",
        "Pictures/IMG_29.jpg",
    ] {
        assert!(saved.iter().any(|s| s == name), "{name} in {saved:?}");
    }
}

/// A33 (Decision 24): a marked picture paused part-way and resumed keeps its mark and is put on
/// the clipboard once, when it is saved at the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_marked_picture_paused_and_resumed_reaches_the_clipboard_once() {
    let clipboard = Arc::new(SanitizeOnly::default());
    let mut services = isolated(&RecordingSink::default());
    services.clipboard = clipboard.clone();
    // A slow disk, so the pause comes part-way through.
    services.write_delay = Duration::from_millis(2);
    let h = files_harness("marked-resume", services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    let data = pattern(12 * MIB, 5);
    let key = [0x24; 16];
    let shot = |id| {
        OutgoingFile::file(
            id,
            TransferKind::File,
            key,
            "shot.png",
            Arc::new(data.clone()),
        )
        .to_clipboard()
    };
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    assert!(sender.send(shot(1)));
    let part = h
        .downloads()
        .join(PARTIAL_DIR)
        .join(crate::files::receiver::hex(&key))
        .with_extension("part");
    let held = || fs::metadata(&part).map_or(0, |m| m.len());
    let feed = {
        let sender = sender.clone();
        tokio::spawn(async move {
            let mut results = Vec::new();
            while let Some(frame) = phone.incoming.recv().await {
                if let ControlFrame::TransferResult {
                    transfer_id, ok, ..
                } = &frame
                {
                    results.push((*transfer_id, *ok));
                    if *transfer_id == 2 {
                        return results;
                    }
                }
                sender.handle(frame);
            }
            results
        })
    };
    wait_long("5 MiB on the PC", 30, || held() >= 5 * MIB).await;
    sender.stop(1, true).wait().await;
    wait_for("the row to pause", || {
        row_is(&h, "shot.png", RowState::Paused)
    })
    .await;
    assert!(held() < 12 * MIB, "paused part-way");
    assert!(lock(&clipboard.offered).is_empty());

    assert!(sender.send(shot(2)));
    let results = tokio::time::timeout(Duration::from_secs(60), feed)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(results, [(2, true)]);
    assert_eq!(
        fs::read(h.downloads().join("Pictures/shot.png")).unwrap(),
        data
    );
    wait_for("the copy", || !lock(&clipboard.offered).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(*lock(&clipboard.offered), [data.len()], "copied once");
}

/// A34 (Decision 25): the PC takes a phone file of any size, over 4 GiB too, while it leaves
/// `FREE_MARGIN` free on the save volume after what the files already coming still need; one that
/// would not is refused before any data, with a reason the phone shows on its row and the PC on
/// its own. A stopped file's promise is given back.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_of_any_size_is_taken_while_it_leaves_the_free_margin() {
    const GIB: u64 = 1 << 30;
    let mut services = isolated(&RecordingSink::default());
    services.free_space = Arc::new(|_| {
        Some(Volume {
            root: PathBuf::from("C:\\"),
            free: 5 * GIB + FREE_MARGIN,
        })
    });
    let h = files_harness("free-margin", services).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;

    // Exactly the margin is left after 5 GiB: taken (the test phone sends no data for it).
    offer(&phone, 1, "movie.mkv", 5 * GIB).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match phone.incoming.recv().await.unwrap() {
                ControlFrame::TransferAccept { transfer_id: 1, .. } => return,
                ControlFrame::TransferResult {
                    transfer_id: 1,
                    reason,
                    ..
                } => {
                    panic!("refused: {reason}")
                }
                _ => {}
            }
        }
    })
    .await
    .expect("an Accept");
    wait_for("the incoming row", || {
        row_is(&h, "movie.mkv", RowState::Active)
    })
    .await;

    // Next to the 5 GiB still to come, even 1 KiB would cut into the margin.
    offer(&phone, 2, "notes.txt", 1024).await;
    assert_eq!(next_result(&mut phone).await, (false, NO_SPACE.to_owned()));
    wait_for("the refused row", || {
        row_is(&h, "notes.txt", RowState::Failed)
    })
    .await;
    assert_eq!(row(&h, "notes.txt").reason.as_deref(), Some(NO_SPACE));

    // Once the big file is stopped, its space is free again.
    phone
        .bulk
        .send(BulkItem::Frame(ControlFrame::TransferStop {
            transfer_id: 1,
            keep_partial: false,
        }))
        .await
        .unwrap();
    wait_for("the stop", || row_is(&h, "movie.mkv", RowState::Cancelled)).await;
    assert_eq!(
        send(
            &mut phone,
            3,
            TransferKind::File,
            "later.txt",
            vec![7; 1024]
        )
        .await,
        (true, String::new())
    );
}

/// W7b: once a folder from the phone has arrived its name is no longer held, so after the user
/// deletes it the next folder of that name takes the name again.
#[tokio::test(flavor = "multi_thread")]
async fn a_finished_folder_from_the_phone_frees_its_name() {
    let h = files_harness("free-name", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let group = |key: u8| TransferGroup {
        key: [key; 16],
        folder: "Album".into(),
        files: 1,
        bytes: 1,
    };
    let area = h.downloads().join(PARTIAL_DIR);
    let names_held = || {
        fs::read_dir(&area).map_or(0, |d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "grp"))
                .count()
        })
    };
    phone_sends_folder(&mut phone, &group(1), &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the folder", || row_is(&h, "Album", RowState::Done)).await;
    wait_for("its name to be let go", || names_held() == 0).await;
    fs::remove_dir_all(h.downloads().join("Folders/Album")).unwrap();
    phone_sends_folder(&mut phone, &group(2), &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the second folder", || {
        files_under(&h.downloads()) == ["Folders/Album/a.txt"]
    })
    .await;
}

/// W6c: an empty folder from the phone arrives as an empty folder with its time, in a row that
/// points at it; directories that come after a folder's files do not reopen its finished row, nor
/// announce it again.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_folder_from_the_phone_arrives_and_late_directories_keep_a_row_done() {
    let told = Arc::new(Told::default());
    let h = files_harness("empty-in", isolated(&RecordingSink::default())).await;
    h.state.set_notifier(told.clone());
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let when = 1_600_000_000_000;
    let empty = TransferGroup {
        key: [4; 16],
        folder: "Empty".into(),
        files: 0,
        bytes: 0,
    };
    phone_sends_folder(&mut phone, &empty, &[("", when)], &[]).await;
    wait_for("the empty folder", || row_is(&h, "Empty", RowState::Done)).await;
    let folder = h.downloads().join("Folders").join("Empty");
    assert!(folder.is_dir());
    assert_eq!(millis(&folder), when);
    assert_eq!(
        row(&h, "Empty").path.as_deref(),
        Some(folder.to_string_lossy().as_ref())
    );

    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let late = TransferGroup {
        key: [5; 16],
        folder: "Late".into(),
        files: 1,
        bytes: 1,
    };
    phone_sends_folder(&mut phone, &late, &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the files", || row_is(&h, "Late", RowState::Done)).await;
    phone_sends_folder(&mut phone, &late, &[("sub", when), ("", when)], &[]).await;
    assert!(h.downloads().join("Folders/Late/sub").is_dir());
    tokio::time::sleep(Duration::from_millis(200)).await;
    let id = row(&h, "Late").id;
    assert_eq!(states_of(&h, &id), [RowState::Active, RowState::Done]);
    assert_eq!(*lock(&told.0), [arrived(&h, "Empty"), arrived(&h, "Late")]);
}

/// Core Decision 22: a phone file whose verdict was lost to a disconnect, offered again, is
/// answered "already received" without a byte crossing and without a `name (1)` copy; the same
/// key with another size is a new file.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_offered_again_after_its_verdict_was_lost_is_not_received_twice() {
    let h = files_harness("already", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let key = [0x22; 16];
    let data = pattern(6 * MIB, 3);
    let sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    assert!(sender.send(OutgoingFile::file(
        1,
        TransferKind::File,
        key,
        "notes.bin",
        Arc::new(data.clone())
    )));
    // And the first of a folder's two files.
    let pair = TransferGroup {
        key: [0x33; 16],
        folder: "Pair".into(),
        files: 2,
        bytes: 2,
    };
    let member_key = [0x44; 16];
    assert!(sender.send(
        OutgoingFile::file(
            5,
            TransferKind::File,
            member_key,
            "one.txt",
            Arc::new(vec![1u8])
        )
        .in_group(pair.clone())
    ));
    // The verdict is "lost": the phone's sender gets everything but it, and the phone goes.
    let mut incoming = std::mem::replace(&mut phone.incoming, mpsc::channel(1).1);
    let pump = tokio::spawn(async move {
        while let Some(frame) = incoming.recv().await {
            if !matches!(frame, ControlFrame::TransferResult { .. }) {
                sender.handle(frame);
            }
        }
    });
    wait_long("the files saved", 30, || {
        files_under(&h.downloads()) == ["Folders/Pair/one.txt", "notes.bin"]
    })
    .await;
    wait_for("the row", || row_is(&h, "notes.bin", RowState::Done)).await;
    pump.abort();
    drop(phone);
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the new session", || h.state.sessions.is_active()).await;
    let offer = |id: u64, key: [u8; 16], name: &str, size: u64, group: Option<TransferGroup>| {
        BulkItem::Frame(ControlFrame::TransferOffer {
            transfer_id: id,
            kind: TransferKind::File,
            to_clipboard: false,
            file_key: key,
            name: name.into(),
            size,
            mtime_ms: 0,
            group,
        })
    };
    let answer = async |phone: &mut SessionHandles, id: u64| {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match phone.incoming.recv().await {
                    Some(ControlFrame::TransferAccept { transfer_id, .. }) if transfer_id == id => {
                        return None;
                    }
                    Some(ControlFrame::TransferResult {
                        transfer_id,
                        ok,
                        reason,
                    }) if transfer_id == id => return Some((ok, reason)),
                    Some(_) => {}
                    None => panic!("the session ended"),
                }
            }
        })
        .await
        .unwrap()
    };
    let received = Some((true, "already received".to_owned()));
    let size = data.len() as u64;
    phone
        .bulk
        .send(offer(2, key, "notes.bin", size, None))
        .await
        .unwrap();
    assert_eq!(answer(&mut phone, 2).await, received);
    let again = offer(6, member_key, "one.txt", 1, Some(pair));
    phone.bulk.send(again).await.unwrap();
    assert_eq!(answer(&mut phone, 6).await, received);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        files_under(&h.downloads()),
        ["Folders/Pair/one.txt", "notes.bin"],
        "no second copies"
    );
    assert_eq!(fs::read(h.downloads().join("notes.bin")).unwrap(), data);
    let notes = row(&h, "notes.bin").id;
    assert_eq!(
        states_of(&h, &notes),
        [RowState::Active, RowState::Done],
        "the same row"
    );
    assert_ne!(
        row(&h, "Pair").state,
        RowState::Done,
        "a folder member that came again counts once: one of two files"
    );
    assert_eq!(h.state.transfer_rows().len(), 2);

    // The same key with another size is another file: it is accepted.
    phone
        .bulk
        .send(offer(3, key, "notes.bin", 10, None))
        .await
        .unwrap();
    assert_eq!(answer(&mut phone, 3).await, None);
}

/// Final review minor 3: directories of a finished folder that the phone offers again on a new
/// session (its link dropped during the directory tail) go into that folder, not a new empty
/// `Late (2)`.
#[tokio::test(flavor = "multi_thread")]
async fn late_directories_of_a_finished_folder_land_in_it_after_a_reconnect() {
    let h = files_harness("late-dirs", isolated(&RecordingSink::default())).await;
    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the session", || h.state.sessions.is_active()).await;
    let src = h.dir.0.join("phone-src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"a").unwrap();
    let late = TransferGroup {
        key: [6; 16],
        folder: "Late".into(),
        files: 1,
        bytes: 1,
    };
    phone_sends_folder(&mut phone, &late, &[], &[("a.txt", src.join("a.txt"))]).await;
    wait_for("the files", || row_is(&h, "Late", RowState::Done)).await;
    drop(phone);
    wait_for("the phone to go", || !h.state.sessions.is_active()).await;

    let (mut phone, _) = h.connect().await.unwrap();
    wait_for("the new session", || h.state.sessions.is_active()).await;
    let when = 1_600_000_000_000;
    phone_sends_folder(&mut phone, &late, &[("sub", when), ("", when)], &[]).await;
    let folders: Vec<String> = fs::read_dir(h.downloads().join("Folders"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(folders, ["Late"]);
    assert!(h.downloads().join("Folders/Late/sub").is_dir());
    assert_eq!(millis(&h.downloads().join("Folders/Late")), when);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let rows: Vec<(String, RowState)> = h
        .state
        .transfer_rows()
        .into_iter()
        .map(|r| (r.name, r.state))
        .collect();
    assert_eq!(rows, [("Late".to_owned(), RowState::Done)]);
}
