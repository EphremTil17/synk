//! Files and folders between the phone engine and an in-process PC over loopback: what the phone
//! saves through its `Storage` (placement, structure, modified times), resume, pause and cancel,
//! refusals and free space, and how many files the phone holds open while it sends a large folder.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

#[expect(dead_code, reason = "these tests use only some of the shared helpers")]
mod common;

use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use common::{Call, HostSession, Mode, TestHost, TestPhone, WAIT};
use synk_core::crypto::random_bytes as random_key;
use synk_core::protocol::{AskAction, ControlFrame, TransferGroup, TransferKind};
use synk_core::transfer::{
    for_receiver, for_sender, Commit, FileSink, Held, IncomingFile, Limits, OutgoingFile, Source,
    TransferEvent, TransferReceiver, TransferSender, TransferState, FREE_MARGIN, PIECE_BYTES,
};
use synk_core::SynkResult;
use synk_ffi::events::Event;
use synk_ffi::incoming::{hex, FILES_OFF, STORAGE_FULL};
use synk_ffi::outgoing::OutItem;

const MIB: u64 = 1024 * 1024;
const _: () = assert!(
    PIECE_BYTES == 4 * MIB,
    "the expected offsets assume 4 MiB pieces"
);

#[expect(
    clippy::cast_possible_truncation,
    reason = "a pseudo-random byte is the low byte of the generator state"
)]
fn data(len: u64, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// Bytes the PC sends; reads past `gate` wait until it moves (at most `WAIT`, so a failed test
/// cannot hang), so a test can stop the data at an exact offset.
struct Gated {
    bytes: Vec<u8>,
    mtime_ms: u64,
    gate: Arc<AtomicU64>,
}

impl Source for Gated {
    fn size(&self) -> u64 {
        self.bytes.len() as u64
    }

    fn mtime_ms(&self) -> u64 {
        self.mtime_ms
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let deadline = Instant::now() + WAIT;
        while offset >= self.gate.load(Ordering::SeqCst) {
            if Instant::now() > deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let end = (offset + buf.len() as u64)
            .min(self.gate.load(Ordering::SeqCst))
            .min(self.size());
        let start = usize::try_from(offset).unwrap();
        let end = usize::try_from(end).unwrap();
        buf[..end - start].copy_from_slice(&self.bytes[start..end]);
        Ok(end - start)
    }
}

fn open_gate() -> Arc<AtomicU64> {
    Arc::new(AtomicU64::new(u64::MAX))
}

/// The PC side of one session: a sender, the routing of the phone's answers to it, and its events.
struct Pc {
    sender: TransferSender,
    events: std_mpsc::Receiver<TransferEvent>,
    /// Final states that arrived while the test waited for something else.
    ended: Mutex<std::collections::HashMap<u64, TransferState>>,
    session: HostSession,
}

impl Pc {
    fn start(host: &TestHost) -> Self {
        let mut session = host.accept_session();
        let (events_tx, events) = std_mpsc::channel();
        let _entered = host.rt.enter();
        let sender = TransferSender::start(
            session.bulk.clone(),
            Arc::new(move |event| {
                let _ = events_tx.send(event);
            }),
        );
        let mut incoming =
            std::mem::replace(&mut session.incoming, tokio::sync::mpsc::channel(1).1);
        let route = sender.clone();
        host.rt.spawn(async move {
            while let Some(frame) = incoming.recv().await {
                if for_sender(&frame) {
                    route.handle(frame);
                }
            }
        });
        Self {
            sender,
            events,
            ended: Mutex::default(),
            session,
        }
    }

    fn send(&self, item: OutgoingFile) {
        assert!(self.sender.send(item));
    }

    /// The next request the phone (the receiver) made of this sender.
    fn wait_asked(&self) -> ([u8; 16], AskAction) {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self
                .events
                .recv_timeout(left)
                .expect("the PC was asked nothing")
            {
                TransferEvent::Asked { key, action, .. } => return (key, action),
                TransferEvent::State {
                    transfer_id, state, ..
                } if state.is_final() => {
                    self.ended.lock().unwrap().insert(transfer_id, state);
                }
                _ => {}
            }
        }
    }

    /// The final state of `id`, whenever it arrived.
    fn wait_end(&self, id: u64) -> TransferState {
        let deadline = Instant::now() + WAIT;
        loop {
            let ended = self.ended.lock().unwrap().remove(&id);
            if let Some(state) = ended {
                return state;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("the PC heard no verdict for {id}"))
            {
                TransferEvent::State {
                    transfer_id, state, ..
                } if state.is_final() => {
                    self.ended.lock().unwrap().insert(transfer_id, state);
                }
                _ => {}
            }
        }
    }
}

fn file(id: u64, key: [u8; 16], name: &str, source: Gated) -> OutgoingFile {
    OutgoingFile::file(id, TransferKind::File, key, name, Arc::new(source))
}

fn gated(bytes: Vec<u8>, mtime_ms: u64, gate: &Arc<AtomicU64>) -> Gated {
    Gated {
        bytes,
        mtime_ms,
        gate: Arc::clone(gate),
    }
}

fn status_of(phone: &mut TestPhone, id: u64) -> Event {
    phone.wait_for(|e| {
        matches!(e, Event::TransferStatus { transfer_id, incoming: true, state, .. }
            if *transfer_id == id && *state != "active")
    })
}

fn offer_of(phone: &mut TestPhone, path: &str) -> Event {
    phone.wait_for(|e| matches!(e, Event::IncomingTransfer { path: p, .. } if p == path))
}

/// Device test of `bdf2b9a`: a folder from a PC whose transfer ids lie above `Long.MAX_VALUE` (it
/// picks its first id anywhere in `u64`), into a name already taken so it becomes `(2)`. Kotlin
/// reads each event's id with `optLong`, which turns a JSON number above `Long.MAX_VALUE` into
/// `Long.MAX_VALUE`, so every member had the same id in the transfer list and the folder never
/// finished there. Now every member is offered and finished under its own exact id.
#[test]
fn a_folder_from_a_pc_with_high_transfer_ids_reaches_kotlin_under_distinct_ids() {
    const FILES: u64 = 40;
    let host = TestHost::start("F12", Mode::Normal);
    let mut phone = TestPhone::start("f12");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let open = open_gate();
    std::fs::create_dir_all(phone.storage.root.join("Folders").join("Photos")).unwrap();
    let first = (1 << 63) + 1;
    let group = TransferGroup {
        key: random_key(),
        folder: "Photos".into(),
        files: FILES,
        bytes: FILES * 65_536,
    };
    for i in 0..FILES {
        let name = format!("IMG_{i:04}.jpg");
        let source = gated(data(65_536, i), 0, &open);
        pc.send(file(first + i, random_key(), &name, source).in_group(group.clone()));
    }
    pc.send(OutgoingFile::directory(first + FILES, random_key(), "", 0).in_group(group));
    let ids: Vec<u64> = (first..=first + FILES).collect();
    for &id in &ids {
        assert_eq!(pc.wait_end(id), TransferState::Done, "{id}");
    }
    let done = |seen: &[Event]| {
        seen.iter()
            .filter(|e| matches!(e, Event::TransferStatus { state: "done", .. }))
            .count()
    };
    while done(&phone.seen) < ids.len() {
        phone.wait_for(|e| matches!(e, Event::TransferStatus { state: "done", .. }));
    }

    let as_kotlin_reads = |event: &Event| {
        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(event).unwrap()).unwrap();
        json["transfer_id"].as_i64().unwrap_or(i64::MAX)
    };
    let (mut offered, mut finished) = (Vec::new(), Vec::new());
    for event in &phone.seen {
        match event {
            Event::IncomingTransfer { .. } => offered.push(as_kotlin_reads(event)),
            Event::TransferStatus { state: "done", .. } => finished.push(as_kotlin_reads(event)),
            _ => {}
        }
    }
    offered.sort_unstable();
    finished.sort_unstable();
    let mut expected: Vec<i64> = ids.iter().map(|id| id.cast_signed()).collect();
    expected.sort_unstable();
    assert_eq!(
        offered, expected,
        "one offer per member, each under its own id"
    );
    assert_eq!(
        finished, expected,
        "one finish per member, each under its own id"
    );
    assert!(phone
        .storage
        .root
        .join("Folders")
        .join("Photos (2)")
        .join("IMG_0039.jpg")
        .is_file());
}

fn mtime_of(path: &std::path::Path) -> u64 {
    let modified = std::fs::metadata(path).unwrap().modified().unwrap();
    u64::try_from(modified.duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap()
}

/// E1: a file lands in the save root itself (the phone does not sort by category) and a folder
/// under `Folders/<name>/` with its structure, empty directory and own modified time; a second
/// folder of the same name goes to `<name> (2)`. Every commit carries the file's modified time,
/// and the published file has it.
#[test]
fn files_and_folders_land_in_place_with_their_structure_and_modified_times() {
    let host = TestHost::start("F1", Mode::Normal);
    let mut phone = TestPhone::start("f1");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let open = open_gate();

    let photo = data(MIB + 17, 1);
    let photo_mtime = 1_700_000_000_123;
    pc.send(file(
        1,
        random_key(),
        "photo.JPG",
        gated(photo.clone(), photo_mtime, &open),
    ));
    assert_eq!(pc.wait_end(1), TransferState::Done);

    let group = |key: [u8; 16]| TransferGroup {
        key,
        folder: "Trip".into(),
        files: 2,
        bytes: 3000 + 5,
    };
    let first = random_key();
    let a = data(3000, 2);
    let b = data(5, 3);
    // Directories after their contents, the folder itself last, as senders offer them.
    let items = [
        file(
            12,
            random_key(),
            "a.txt",
            gated(a.clone(), 1_650_000_000_000, &open),
        ),
        file(
            13,
            random_key(),
            "sub/b.bin",
            gated(b.clone(), 1_650_000_001_000, &open),
        ),
        OutgoingFile::directory(10, random_key(), "sub", 1_600_000_000_000),
        OutgoingFile::directory(11, random_key(), "empty", 1_600_000_001_000),
        OutgoingFile::directory(14, random_key(), "", 1_600_000_002_000),
    ];
    for item in items {
        pc.send(item.in_group(group(first)));
    }
    for id in 10..=14 {
        assert_eq!(pc.wait_end(id), TransferState::Done, "item {id}");
    }
    pc.send(
        file(20, random_key(), "a.txt", gated(a.clone(), 0, &open)).in_group(group(random_key())),
    );
    assert_eq!(pc.wait_end(20), TransferState::Done);

    let calls = phone.storage.calls();
    let mut published: Vec<(String, u64)> = calls
        .iter()
        .filter_map(|call| match call {
            Call::Publish { rel_path, mtime_ms } => Some((rel_path.clone(), *mtime_ms)),
            _ => None,
        })
        .collect();
    // Commits run on a pool, so files of one folder may publish in any order.
    published.sort();
    assert_eq!(
        published,
        [
            ("Folders/Trip (2)/a.txt".to_owned(), 0),
            ("Folders/Trip/a.txt".to_owned(), 1_650_000_000_000),
            ("Folders/Trip/sub/b.bin".to_owned(), 1_650_000_001_000),
            ("photo.JPG".to_owned(), photo_mtime),
        ]
    );
    let dirs: Vec<&Call> = calls
        .iter()
        .filter(|call| matches!(call, Call::MakeDir { .. }))
        .collect();
    assert_eq!(
        dirs,
        [
            &Call::MakeDir {
                rel_path: "Folders/Trip/sub".into(),
                mtime_ms: 1_600_000_000_000
            },
            &Call::MakeDir {
                rel_path: "Folders/Trip/empty".into(),
                mtime_ms: 1_600_000_001_000
            },
            &Call::MakeDir {
                rel_path: "Folders/Trip".into(),
                mtime_ms: 1_600_000_002_000
            },
        ]
    );

    let root = &phone.storage.root;
    let saved = root.join("photo.JPG");
    assert_eq!(std::fs::read(&saved).unwrap(), photo);
    assert_eq!(mtime_of(&saved), photo_mtime, "set through the descriptor");
    let trip = root.join("Folders").join("Trip");
    assert_eq!(std::fs::read(trip.join("a.txt")).unwrap(), a);
    assert_eq!(std::fs::read(trip.join("sub").join("b.bin")).unwrap(), b);
    assert_eq!(mtime_of(&trip.join("a.txt")), 1_650_000_000_000);
    assert!(trip.join("empty").is_dir());
    assert_eq!(
        std::fs::read(root.join("Folders").join("Trip (2)").join("a.txt")).unwrap(),
        a
    );
    assert_eq!(
        std::fs::read_dir(phone.storage.partials()).unwrap().count(),
        0,
        "no partial is left behind"
    );

    // What the transfer list hears: the offer with its folder, and where the file went.
    let offer = offer_of(&mut phone, "Folders/Trip/sub/b.bin");
    let Event::IncomingTransfer {
        transfer_id,
        category,
        group_folder,
        group_files,
        group_bytes,
        group_key,
        ..
    } = offer
    else {
        unreachable!()
    };
    assert_eq!(
        (category, group_folder.as_str(), group_files, group_bytes),
        ("folders", "Trip", 2, 3005)
    );
    assert_eq!(group_key.len(), 32);
    let Event::TransferStatus { uri, state, .. } = status_of(&mut phone, transfer_id) else {
        unreachable!()
    };
    assert_eq!(state, "done");
    assert_eq!(std::path::Path::new(&uri), trip.join("sub").join("b.bin"));
}

/// A folder of small files paused between two files (so no member has a resume record) goes on
/// into the same folder after the phone restarts. Once its row finished, its directories arriving
/// late on a new link still land in it, while its name is free again: another folder of that name
/// gets `Pics (2)` only while `Pics` exists.
#[test]
fn a_folder_paused_between_files_resumes_into_the_same_folder_after_a_restart() {
    let host = TestHost::start("F6", Mode::Normal);
    let mut phone = TestPhone::start("f6");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let open = open_gate();
    let key = random_key();
    let group = TransferGroup {
        key,
        folder: "Pics".into(),
        files: 2,
        bytes: 20,
    };
    let small = |seed| gated(data(10, seed), 0, &open);
    pc.send(file(1, random_key(), "a.jpg", small(1)).in_group(group.clone()));
    assert_eq!(pc.wait_end(1), TransferState::Done);

    pc.session.closed.close();
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    phone.restart();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let pc = Pc::start(&host);
    pc.send(file(2, random_key(), "b.jpg", small(2)).in_group(group.clone()));
    assert_eq!(pc.wait_end(2), TransferState::Done);
    let folders = phone.storage.root.join("Folders");
    assert!(folders.join("Pics").join("a.jpg").is_file());
    assert!(
        folders.join("Pics").join("b.jpg").is_file(),
        "the second file joined the first"
    );
    assert!(!folders.join("Pics (2)").exists());

    // Its row finished with the files; its directories come on a new link, after a restart.
    phone.engine.finish_group(key);
    pc.session.closed.close();
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    phone.restart();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let pc = Pc::start(&host);
    pc.send(OutgoingFile::directory(3, random_key(), "sub", 0).in_group(group.clone()));
    pc.send(OutgoingFile::directory(4, random_key(), "", 0).in_group(group.clone()));
    assert_eq!(pc.wait_end(3), TransferState::Done);
    assert_eq!(pc.wait_end(4), TransferState::Done);
    assert!(
        folders.join("Pics").join("sub").is_dir(),
        "a late directory joined its folder"
    );
    assert!(!folders.join("Pics (2)").exists());

    let fresh = || TransferGroup {
        key: random_key(),
        ..group.clone()
    };
    pc.send(file(5, random_key(), "c.jpg", small(3)).in_group(fresh()));
    assert_eq!(pc.wait_end(5), TransferState::Done);
    assert!(
        folders.join("Pics (2)").join("c.jpg").is_file(),
        "Pics exists"
    );
    std::fs::remove_dir_all(folders.join("Pics")).unwrap();
    pc.send(file(6, random_key(), "d.jpg", small(4)).in_group(fresh()));
    assert_eq!(pc.wait_end(6), TransferState::Done);
    assert!(
        folders.join("Pics").join("d.jpg").is_file(),
        "a finished folder no longer holds its name"
    );
}

/// Waits until the phone's only partial holds at least `len` bytes.
fn wait_partial(phone: &TestPhone, len: u64) {
    let deadline = Instant::now() + WAIT;
    loop {
        // The directory listing's sizes lag behind an open file on Windows: ask the file.
        let held = std::fs::read_dir(phone.storage.partials())
            .ok()
            .and_then(|mut dir| dir.next())
            .and_then(|entry| std::fs::metadata(entry.ok()?.path()).ok())
            .map_or(0, |meta| meta.len());
        if held >= len {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the partial reached only {held} bytes"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn resumable_bytes(offer: &Event) -> u64 {
    match offer {
        Event::IncomingTransfer {
            resumable_bytes, ..
        } => *resumable_bytes,
        _ => unreachable!(),
    }
}

fn incoming_id(offer: &Event) -> u64 {
    match offer {
        Event::IncomingTransfer { transfer_id, .. } => *transfer_id,
        _ => unreachable!(),
    }
}

/// E2: a 64 MiB file whose link drops just under 20 MiB resumes from 16 MiB (the whole pieces
/// held) after a reconnect; one the phone pauses just under 25 MiB resumes from 24 MiB; one the
/// phone cancels starts over, its partial deleted.
#[test]
fn a_dropped_or_paused_file_resumes_and_a_cancelled_one_starts_over() {
    let host = TestHost::start("F2", Mode::Normal);
    let mut phone = TestPhone::start("f2");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let video = data(64 * MIB, 4);
    let key = random_key();

    let gate = Arc::new(AtomicU64::new(20 * MIB));
    pc.send(file(1, key, "clip.mp4", gated(video.clone(), 0, &gate)));
    let offer = offer_of(&mut phone, "clip.mp4");
    assert_eq!(resumable_bytes(&offer), 0);
    // Incoming progress reaches the transfer list, as outgoing progress does.
    let first = incoming_id(&offer);
    phone.wait_for(|e| {
        matches!(e, Event::TransferProgress { transfer_id, incoming: true, done, total, .. }
            if *transfer_id == first && *done > 0 && *total == 64 * MIB)
    });
    // The sender streams whole blocks, so the data stops at the last block below the gate.
    wait_partial(&phone, 19 * MIB);
    pc.session.closed.close();
    // The receiver thread ends after the session: its partial is kept and the row fails.
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    phone.wait_for(|e| matches!(e, Event::TransferStatus { state: "failed", reason, .. } if reason == "disconnected"));
    gate.store(u64::MAX, Ordering::SeqCst);

    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let pc = Pc::start(&host);
    pc.send(file(2, key, "clip.mp4", gated(video.clone(), 0, &gate)));
    assert_eq!(
        resumable_bytes(&offer_of(&mut phone, "clip.mp4")),
        16 * MIB,
        "four whole pieces survived the drop"
    );
    assert_eq!(pc.wait_end(2), TransferState::Done);
    let saved = phone.storage.root.join("clip.mp4");
    assert!(std::fs::read(&saved).unwrap() == video);
    let created = |phone: &TestPhone| {
        phone
            .storage
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Create(_)))
            .count()
    };
    assert_eq!(created(&phone), 1, "the resume reused the partial");

    // Paused on the phone just under 25 MiB, then sent again: it continues from 24 MiB.
    let song = data(64 * MIB, 5);
    let key = random_key();
    let gate = Arc::new(AtomicU64::new(25 * MIB));
    pc.send(file(3, key, "song.flac", gated(song.clone(), 0, &gate)));
    let id = incoming_id(&offer_of(&mut phone, "song.flac"));
    wait_partial(&phone, 24 * MIB);
    assert!(phone.engine.stop_transfer(id, true, true));
    assert!(matches!(
        status_of(&mut phone, id),
        Event::TransferStatus {
            state: "paused",
            by_peer: false,
            ..
        }
    ));
    assert_eq!(pc.wait_end(3), TransferState::Paused);
    gate.store(u64::MAX, Ordering::SeqCst);
    pc.send(file(4, key, "song.flac", gated(song.clone(), 0, &gate)));
    assert_eq!(
        resumable_bytes(&offer_of(&mut phone, "song.flac")),
        24 * MIB
    );
    assert_eq!(pc.wait_end(4), TransferState::Done);
    assert!(std::fs::read(phone.storage.root.join("song.flac")).unwrap() == song);

    // Cancelled on the phone: the partial is deleted and the next attempt starts at 0.
    let doc = data(16 * MIB, 6);
    let key = random_key();
    let gate = Arc::new(AtomicU64::new(12 * MIB));
    pc.send(file(5, key, "doc.pdf", gated(doc.clone(), 0, &gate)));
    let id = incoming_id(&offer_of(&mut phone, "doc.pdf"));
    wait_partial(&phone, 11 * MIB);
    assert!(phone.engine.stop_transfer(id, true, false));
    assert!(matches!(
        status_of(&mut phone, id),
        Event::TransferStatus {
            state: "cancelled",
            ..
        }
    ));
    assert_eq!(pc.wait_end(5), TransferState::Cancelled);
    assert!(
        phone
            .storage
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Delete(_))),
        "the partial was deleted"
    );
    gate.store(u64::MAX, Ordering::SeqCst);
    pc.send(file(6, key, "doc.pdf", gated(doc.clone(), 0, &gate)));
    assert_eq!(resumable_bytes(&offer_of(&mut phone, "doc.pdf")), 0);
    assert_eq!(pc.wait_end(6), TransferState::Done);
    assert!(std::fs::read(phone.storage.root.join("doc.pdf")).unwrap() == doc);
}

/// E3: an offer that does not fit in the free space less `FREE_MARGIN` is refused with "Phone
/// storage is full"; a committed file gives its space back to the next; a new folder that does not
/// fit as a whole is refused file by file before anything is written, though each file would fit
/// alone. With receiving files off every file is refused with its own reason. The PC hears all.
#[test]
fn offers_are_refused_when_storage_is_full_or_receiving_is_off() {
    let host = TestHost::start("F3", Mode::Normal);
    let mut phone = TestPhone::start("f3");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let open = open_gate();

    *phone.storage.free.lock().unwrap() = Some(FREE_MARGIN + MIB);
    pc.send(file(
        1,
        random_key(),
        "big.zip",
        gated(data(MIB + 1, 7), 0, &open),
    ));
    let TransferState::Failed(reason) = pc.wait_end(1) else {
        panic!("not refused")
    };
    assert_eq!(reason, STORAGE_FULL);
    let id = incoming_id(&offer_of(&mut phone, "big.zip"));
    assert!(
        matches!(status_of(&mut phone, id), Event::TransferStatus { state: "failed", ref reason, .. } if reason == STORAGE_FULL)
    );
    pc.send(file(
        2,
        random_key(),
        "fits.zip",
        gated(data(MIB, 8), 0, &open),
    ));
    assert_eq!(
        pc.wait_end(2),
        TransferState::Done,
        "exactly the free space above the margin fits"
    );
    pc.send(file(
        3,
        random_key(),
        "again.zip",
        gated(data(MIB, 9), 0, &open),
    ));
    assert_eq!(
        pc.wait_end(3),
        TransferState::Done,
        "a committed file no longer holds space"
    );

    let album = TransferGroup {
        key: random_key(),
        folder: "Album".into(),
        files: 2,
        bytes: 3 * MIB / 2,
    };
    let members = |first: u64| {
        [
            file(
                first,
                random_key(),
                "a.bin",
                gated(data(3 * MIB / 4, 10), 0, &open),
            ),
            file(
                first + 1,
                random_key(),
                "b.bin",
                gated(data(3 * MIB / 4, 11), 0, &open),
            ),
            OutgoingFile::directory(first + 2, random_key(), "", 0),
        ]
    };
    for item in members(10) {
        pc.send(item.in_group(album.clone()));
    }
    for id in 10..=12 {
        let TransferState::Failed(reason) = pc.wait_end(id) else {
            panic!("member {id} not refused")
        };
        assert_eq!(reason, STORAGE_FULL);
    }
    assert!(
        !phone.storage.calls().iter().any(|call| matches!(call,
            Call::Create(rel) | Call::MakeDir { rel_path: rel, .. } if rel.contains("Album"))),
        "nothing of the folder was written"
    );
    *phone.storage.free.lock().unwrap() = Some(FREE_MARGIN + 2 * MIB);
    for item in members(20) {
        pc.send(item.in_group(album.clone()));
    }
    for id in 20..=22 {
        assert_eq!(pc.wait_end(id), TransferState::Done, "member {id}");
    }
    assert!(phone
        .storage
        .root
        .join("Folders")
        .join("Album")
        .join("b.bin")
        .is_file());

    *phone.storage.free.lock().unwrap() = None;
    phone.engine.set_files_receive(false);
    pc.send(file(
        30,
        random_key(),
        "a.txt",
        gated(data(10, 9), 0, &open),
    ));
    let TransferState::Failed(reason) = pc.wait_end(30) else {
        panic!("not refused")
    };
    assert_eq!(reason, FILES_OFF);
    assert!(
        !phone
            .storage
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Create(rel) if rel.contains("a.txt"))),
        "nothing was created"
    );
}

/// A file being received is promised only the bytes it has yet to write: those it wrote already
/// left the free space, so they are not counted twice and a second file that fits is accepted. A
/// paused file gives back what it was still promised.
#[test]
fn written_bytes_are_not_counted_twice_against_the_free_space() {
    let host = TestHost::start("F7", Mode::Normal);
    let mut phone = TestPhone::start("f7");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    *phone.storage.capacity.lock().unwrap() = Some(FREE_MARGIN + 12 * MIB);
    let open = open_gate();

    let gate = Arc::new(AtomicU64::new(6 * MIB));
    pc.send(file(
        1,
        random_key(),
        "big.bin",
        gated(data(8 * MIB, 13), 0, &gate),
    ));
    let big = incoming_id(&offer_of(&mut phone, "big.bin"));
    wait_partial(&phone, 5 * MIB);
    // About 6 MiB written: 6 MiB free above the margin, 2 MiB of it still promised.
    pc.send(file(
        2,
        random_key(),
        "small.bin",
        gated(data(3 * MIB, 14), 0, &open),
    ));
    // The offer is decided before its event; a refusal would fail it at once.
    offer_of(&mut phone, "small.bin");
    assert!(phone.engine.stop_transfer(big, true, true));
    assert_eq!(pc.wait_end(1), TransferState::Paused);
    gate.store(u64::MAX, Ordering::SeqCst);
    assert_eq!(pc.wait_end(2), TransferState::Done, "the second file fit");

    // About 9 MiB held: 3 MiB free above the margin, none of it promised to the paused file.
    pc.send(file(
        3,
        random_key(),
        "third.bin",
        gated(data(3 * MIB - 4096, 15), 0, &open),
    ));
    assert_eq!(
        pc.wait_end(3),
        TransferState::Done,
        "the paused file holds no promise"
    );
}

/// Credit flow control: while the phone's disk takes 100 ms per write, the PC keeps at most a
/// window of file data ahead of it, the frame queue in front of the receiver holds that window, and
/// so the session reader never waits on the disk: clipboard text from the PC still arrives at once.
#[test]
#[expect(
    clippy::print_stderr,
    reason = "the measurement is part of the acceptance record"
)]
fn a_slow_disk_never_holds_up_clipboard_text_from_the_pc() {
    let host = TestHost::start("F9", Mode::Normal);
    let mut phone = TestPhone::start("f9");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    phone.storage.slow_writes.store(true, Ordering::SeqCst);
    let movie = data(48 * MIB, 17);
    pc.send(file(
        1,
        random_key(),
        "movie.mkv",
        gated(movie.clone(), 0, &open_gate()),
    ));
    offer_of(&mut phone, "movie.mkv");
    wait_partial(&phone, 1);

    let mut worst = Duration::ZERO;
    let mut samples = 0;
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        let text = format!("clip {samples}");
        let sent = Instant::now();
        host.rt
            .block_on(pc.session.hi.send(ControlFrame::ClipboardText(
                synk_core::protocol::ClipboardTextFrame {
                    text: text.clone(),
                    sensitive: false,
                },
            )))
            .unwrap();
        phone.wait_for(|e| matches!(e, Event::IncomingClipboardText { text: t, .. } if *t == text));
        worst = worst.max(sent.elapsed());
        samples += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    eprintln!("{samples} clipboard texts while the disk took 100 ms per write, worst {worst:?}");
    assert!(
        worst < Duration::from_millis(500),
        "a clipboard text took {worst:?}"
    );
    phone.storage.slow_writes.store(false, Ordering::SeqCst);
    assert_eq!(pc.wait_end(1), TransferState::Done);
    assert!(std::fs::read(phone.storage.root.join("movie.mkv")).unwrap() == movie);
}

/// A pause made on the phone goes ahead of the file data already waiting for a slow disk: it takes
/// effect after the write under way, not after a window of queued chunks (about a minute here).
#[test]
fn a_pause_on_the_phone_goes_ahead_of_data_waiting_for_a_slow_disk() {
    let host = TestHost::start("F11", Mode::Normal);
    let mut phone = TestPhone::start("f11");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    phone.storage.slow_writes.store(true, Ordering::SeqCst);
    pc.send(file(
        1,
        random_key(),
        "movie.mkv",
        gated(data(48 * MIB, 20), 0, &open_gate()),
    ));
    let id = incoming_id(&offer_of(&mut phone, "movie.mkv"));
    wait_partial(&phone, 1);
    // A window of chunks reaches the phone at once and waits for the disk.
    std::thread::sleep(Duration::from_millis(500));
    let asked = Instant::now();
    assert!(phone.engine.stop_transfer(id, true, true));
    let Event::TransferStatus { state, .. } = status_of(&mut phone, id) else {
        unreachable!()
    };
    let took = asked.elapsed();
    assert_eq!(state, "paused");
    assert!(took < Duration::from_secs(1), "the pause took {took:?}");
    phone.storage.slow_writes.store(false, Ordering::SeqCst);
    assert_eq!(pc.wait_end(1), TransferState::Paused);
}

/// A file offered again after its result was lost (same key and size) is answered as received,
/// also after the phone restarts: no second copy appears and the row points at the first. The
/// same key with another size is a new file.
#[test]
fn a_file_offered_again_after_a_lost_result_is_not_saved_twice() {
    let host = TestHost::start("F10", Mode::Normal);
    let mut phone = TestPhone::start("f10");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let open = open_gate();
    let key = random_key();
    let notes = data(2 * MIB, 18);
    pc.send(file(1, key, "notes.bin", gated(notes.clone(), 0, &open)));
    assert_eq!(pc.wait_end(1), TransferState::Done);
    let saved = phone.storage.root.join("notes.bin");

    let again = |phone: &mut TestPhone, pc: &Pc, id: u64| {
        pc.send(file(id, key, "notes.bin", gated(notes.clone(), 0, &open)));
        assert_eq!(pc.wait_end(id), TransferState::Done);
        let Event::TransferStatus { state, uri, .. } = status_of(phone, id) else {
            unreachable!()
        };
        assert_eq!(
            (state, std::path::Path::new(&uri)),
            ("done", saved.as_path())
        );
    };
    again(&mut phone, &pc, 2);

    pc.session.closed.close();
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    phone.restart();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let pc = Pc::start(&host);
    again(&mut phone, &pc, 3);
    let creates = |phone: &TestPhone| {
        phone
            .storage
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Create(_)))
            .count()
    };
    assert_eq!(creates(&phone), 1, "received once");
    assert!(!phone.storage.root.join("notes (2).bin").exists());

    pc.send(file(4, key, "notes.bin", gated(data(MIB, 19), 0, &open)));
    assert_eq!(pc.wait_end(4), TransferState::Done);
    assert_eq!(creates(&phone), 2, "another size is another file");
}

/// A file the platform cannot publish fails, and its partial and resume record are deleted.
#[test]
fn a_file_that_cannot_be_published_fails_and_leaves_nothing() {
    let host = TestHost::start("F8", Mode::Normal);
    let mut phone = TestPhone::start("f8");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    phone.storage.fail_publish.store(true, Ordering::SeqCst);

    pc.send(file(
        1,
        random_key(),
        "x.bin",
        gated(data(MIB, 15), 0, &open_gate()),
    ));
    assert!(matches!(pc.wait_end(1), TransferState::Failed(_)));
    assert!(phone
        .storage
        .calls()
        .iter()
        .any(|call| matches!(call, Call::Delete(_))));
    assert_eq!(
        std::fs::read_dir(phone.storage.partials()).unwrap().count(),
        0,
        "the partial was deleted"
    );
    assert_eq!(phone.engine.kept_partials().len(), 0, "and its record");
}

/// The PC end of a session that receives into memory and counts what it saved.
#[derive(Clone, Default)]
struct Counting {
    saved: Arc<Mutex<u64>>,
}

impl FileSink for Counting {
    type Partial = ();

    fn begin(&mut self, _: &IncomingFile<'_>) -> SynkResult<((), Option<Held>)> {
        Ok(((), None))
    }
    fn make_dir(&mut self, _: &IncomingFile<'_>) -> SynkResult<()> {
        Ok(())
    }
    fn group_folder(&mut self, _: &[u8; 16], folder: &str) -> SynkResult<String> {
        Ok(folder.to_owned())
    }
    fn truncate(&mut self, (): &mut (), _: u64) -> SynkResult<()> {
        Ok(())
    }
    fn write_at(&mut self, (): &mut (), _: u64, _: &[u8]) -> SynkResult<()> {
        Ok(())
    }
    fn commit(&mut self, (): (), _: u64, done: Commit) {
        *self.saved.lock().unwrap() += 1;
        done.finish(Ok(()));
    }
    fn abort(&mut self, (): (), _: bool) {}
    fn discard(&mut self, _: &[u8; 16], _: bool) {}
}

/// What the PC's receiver thread is given: the phone's frames, and the test's requests.
enum PcIn {
    Frame(ControlFrame),
    Ask([u8; 16], AskAction),
}

/// Let the PC receive what the phone sends, on a thread of its own. Returns where to send it
/// requests and its receiver's events.
fn pc_receives(
    host: &TestHost,
    mut session: HostSession,
    sink: Counting,
) -> (std_mpsc::Sender<PcIn>, std_mpsc::Receiver<TransferEvent>) {
    let (inputs, inbox) = std_mpsc::channel::<PcIn>();
    let (events_tx, events) = std_mpsc::channel();
    let hi = session.hi.clone();
    std::thread::spawn(move || {
        let limits = Limits {
            max_image_bytes: u64::MAX,
        };
        let replies = Arc::new(move |reply| {
            let _ = hi.blocking_send(reply);
        });
        let on_event = Arc::new(move |event| {
            let _ = events_tx.send(event);
        });
        let mut receiver = TransferReceiver::new(sink, limits, replies, on_event);
        while let Ok(input) = inbox.recv() {
            match input {
                PcIn::Frame(frame) => receiver.handle(&frame),
                PcIn::Ask(key, action) => receiver.ask(key, false, action),
            }
        }
    });
    let frames = inputs.clone();
    host.rt.spawn(async move {
        let _keep = (session.bulk, session.closed);
        while let Some(frame) = session.incoming.recv().await {
            if for_receiver(&frame) && frames.send(PcIn::Frame(frame)).is_err() {
                return;
            }
        }
    });
    (inputs, events)
}

/// E2, asks: the phone asks the PC (its sender) to resume a paused file, to cancel one (which
/// deletes what the phone kept at once), and about one the PC no longer has; the PC asks the
/// phone to retry a file it sent, and about one the phone no longer has.
#[test]
fn either_side_can_ask_the_sender_to_resume_retry_or_cancel() {
    let host = TestHost::start("F5", Mode::Normal);
    let mut phone = TestPhone::start("f5");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);

    // Paused on the phone, then resumed by asking the PC: it continues from 24 MiB.
    let song = data(64 * MIB, 11);
    let key = random_key();
    let gate = Arc::new(AtomicU64::new(25 * MIB));
    pc.send(file(1, key, "song.flac", gated(song.clone(), 0, &gate)));
    let id = incoming_id(&offer_of(&mut phone, "song.flac"));
    wait_partial(&phone, 24 * MIB);
    assert!(phone.engine.stop_transfer(id, true, true));
    assert_eq!(pc.wait_end(1), TransferState::Paused);
    gate.store(u64::MAX, Ordering::SeqCst);
    assert!(phone.engine.ask(key, false, AskAction::Resume));
    assert_eq!(pc.wait_asked(), (key, AskAction::Resume));
    pc.send(file(2, key, "song.flac", gated(song.clone(), 0, &gate)));
    assert_eq!(
        resumable_bytes(&offer_of(&mut phone, "song.flac")),
        24 * MIB
    );
    assert_eq!(pc.wait_end(2), TransferState::Done);
    assert!(std::fs::read(phone.storage.root.join("song.flac")).unwrap() == song);

    // Paused, then cancelled by asking: the phone deletes its partial at once, the PC hears it.
    let key = random_key();
    let gate = Arc::new(AtomicU64::new(9 * MIB));
    pc.send(file(3, key, "doc.pdf", gated(data(16 * MIB, 12), 0, &gate)));
    let id = incoming_id(&offer_of(&mut phone, "doc.pdf"));
    wait_partial(&phone, 8 * MIB);
    assert!(phone.engine.stop_transfer(id, true, true));
    assert_eq!(pc.wait_end(3), TransferState::Paused);
    gate.store(u64::MAX, Ordering::SeqCst);
    let deletes = |phone: &TestPhone| {
        phone
            .storage
            .calls()
            .iter()
            .filter(|call| matches!(call, Call::Delete(_)))
            .count()
    };
    assert_eq!(deletes(&phone), 0, "a pause keeps the partial");
    assert_eq!(phone.engine.kept_partials().len(), 1);
    assert!(phone.engine.ask(key, false, AskAction::Cancel));
    assert_eq!(pc.wait_asked(), (key, AskAction::Cancel));
    assert_eq!(deletes(&phone), 1, "the cancel deleted the kept partial");
    assert_eq!(
        std::fs::read_dir(phone.storage.partials()).unwrap().count(),
        0
    );
    assert_eq!(phone.engine.kept_partials().len(), 0);

    // A folder paused on the phone, then cancelled as a whole by asking: its kept member goes.
    let group = TransferGroup {
        key: random_key(),
        folder: "Docs".into(),
        files: 2,
        bytes: 16 * MIB + 10,
    };
    let gate = Arc::new(AtomicU64::new(9 * MIB));
    pc.send(
        file(
            4,
            random_key(),
            "big.pdf",
            gated(data(16 * MIB, 16), 0, &gate),
        )
        .in_group(group.clone()),
    );
    offer_of(&mut phone, "Folders/Docs/big.pdf");
    wait_partial(&phone, 8 * MIB);
    assert!(phone.engine.stop_group(group.key, true, true));
    assert_eq!(pc.wait_end(4), TransferState::Paused);
    gate.store(u64::MAX, Ordering::SeqCst);
    assert_eq!(phone.engine.kept_partials().len(), 1, "the pause kept it");
    assert!(phone.engine.ask(group.key, true, AskAction::Cancel));
    assert_eq!(pc.wait_asked(), (group.key, AskAction::Cancel));
    assert_eq!(
        std::fs::read_dir(phone.storage.partials()).unwrap().count(),
        0,
        "the folder's cancel deleted its kept member"
    );
    assert_eq!(phone.engine.kept_partials().len(), 0);

    // A file the PC no longer has: it answers, and the phone hears why.
    let gone = random_key();
    assert!(phone.engine.ask(gone, false, AskAction::Retry));
    assert_eq!(pc.wait_asked(), (gone, AskAction::Retry));
    pc.sender
        .unavailable(gone, false, "Synk on the PC no longer has this file");
    let heard = phone.wait_for(|e| matches!(e, Event::TransferUnavailable { .. }));
    assert_eq!(
        heard,
        Event::TransferUnavailable {
            key: hex(&gone),
            whole_group: false,
            reason: "Synk on the PC no longer has this file".into(),
        }
    );

    // The other way round, on a new link: the PC receives and asks the phone, its sender.
    phone.engine.disconnect();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let sink = Counting::default();
    let (to_pc, pc_events) = pc_receives(&host, host.accept_session(), sink.clone());
    let path = phone.root.join("photo.jpg");
    std::fs::write(&path, data(MIB, 13)).unwrap();
    let key = random_key();
    let item = |transfer_id| OutItem {
        transfer_id,
        directory: false,
        to_clipboard: false,
        file_key: key,
        name: "photo.jpg".into(),
        uri: path.to_string_lossy().into_owned(),
        size: MIB,
        mtime_ms: 0,
        group: None,
    };
    assert!(phone.engine.send_item(item(100)));
    phone.wait_for(|e| {
        matches!(
            e,
            Event::TransferStatus {
                transfer_id: 100,
                state: "done",
                ..
            }
        )
    });
    to_pc.send(PcIn::Ask(key, AskAction::Retry)).unwrap();
    let asked = phone.wait_for(|e| matches!(e, Event::TransferAsked { .. }));
    assert_eq!(
        asked,
        Event::TransferAsked {
            key: hex(&key),
            whole_group: false,
            action: "retry"
        }
    );
    assert!(phone.engine.send_item(item(101)));
    phone.wait_for(|e| {
        matches!(
            e,
            Event::TransferStatus {
                transfer_id: 101,
                state: "done",
                ..
            }
        )
    });
    assert_eq!(
        *sink.saved.lock().unwrap(),
        2,
        "the retry was received again"
    );

    let gone = random_key();
    to_pc.send(PcIn::Ask(gone, AskAction::Cancel)).unwrap();
    let asked = phone.wait_for(|e| matches!(e, Event::TransferAsked { .. }));
    assert!(matches!(
        asked,
        Event::TransferAsked {
            action: "cancel",
            ..
        }
    ));
    assert!(phone
        .engine
        .unavailable(gone, false, "The phone no longer has this file"));
    let deadline = Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let TransferEvent::Unavailable { key, reason, .. } = pc_events
            .recv_timeout(left)
            .expect("the PC heard no answer")
        {
            assert_eq!(
                (key, reason.as_str()),
                (gone, "The phone no longer has this file")
            );
            break;
        }
    }
}

/// E4: sending a folder of 1,000 files opens each file only while it streams: never more than a
/// handful at once.
#[test]
#[expect(
    clippy::print_stderr,
    reason = "the measurement is part of the acceptance record"
)]
fn a_folder_of_a_thousand_files_is_sent_with_a_handful_of_files_open() {
    const FILES: u64 = 1000;
    let host = TestHost::start("F4", Mode::Normal);
    let mut phone = TestPhone::start("f4");
    phone.pair_and_connect(&host);
    let sink = Counting::default();
    let _pc = pc_receives(&host, host.accept_session(), sink.clone());

    let dir = phone.root.join("outbox");
    std::fs::create_dir_all(&dir).unwrap();
    let group = TransferGroup {
        key: random_key(),
        folder: "Many".into(),
        files: FILES,
        bytes: 0,
    };
    let mut bytes = 0;
    let mut items = Vec::new();
    for i in 0..FILES {
        let path = dir.join(format!("{i}.bin"));
        std::fs::write(&path, data(1000 + i, i)).unwrap();
        bytes += 1000 + i;
        items.push(OutItem {
            transfer_id: 1000 + i,
            directory: false,
            to_clipboard: false,
            file_key: random_key(),
            name: format!("part {}/{i}.bin", i % 10),
            uri: path.to_string_lossy().into_owned(),
            size: 1000 + i,
            mtime_ms: 0,
            group: None,
        });
    }
    let started = Instant::now();
    for mut item in items {
        item.group = Some(TransferGroup {
            bytes,
            ..group.clone()
        });
        assert!(phone.engine.send_item(item));
    }
    let mut done = 0;
    while done < FILES {
        phone.wait_for(|e| {
            matches!(
                e,
                Event::TransferStatus {
                    incoming: false,
                    state: "done",
                    ..
                }
            )
        });
        done += 1;
    }
    let took = started.elapsed();
    assert_eq!(*sink.saved.lock().unwrap(), FILES);
    let most = phone.storage.most_reading.load(Ordering::SeqCst);
    eprintln!("E4: {FILES} files sent in {took:?}; at most {most} open at once");
    assert!(most <= 4, "{most} files were open at once");
    assert_eq!(
        phone.storage.reading.load(Ordering::SeqCst),
        0,
        "all closed"
    );
}

/// Deleting a failed or cancelled row on the phone, with no PC connected, discards what it kept
/// for a resume: a file's partial and a folder's kept member go, another file's partial stays.
#[test]
fn deleting_a_row_offline_discards_what_it_kept_for_a_resume() {
    let host = TestHost::start("F13", Mode::Normal);
    let mut phone = TestPhone::start("f13");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let gate = Arc::new(AtomicU64::new(5 * MIB));
    let group = TransferGroup {
        key: random_key(),
        folder: "Docs".into(),
        files: 2,
        bytes: 16 * MIB + 10,
    };
    let file_key = random_key();
    let items = [
        (
            file(1, file_key, "a.pdf", gated(data(16 * MIB, 21), 0, &gate)),
            "a.pdf",
        ),
        (
            file(
                2,
                random_key(),
                "big.pdf",
                gated(data(16 * MIB, 22), 0, &gate),
            )
            .in_group(group.clone()),
            "Folders/Docs/big.pdf",
        ),
        (
            file(
                3,
                random_key(),
                "c.pdf",
                gated(data(16 * MIB, 23), 0, &gate),
            ),
            "c.pdf",
        ),
    ];
    for (n, (item, path)) in (1..).zip(items) {
        pc.send(item);
        let id = incoming_id(&offer_of(&mut phone, path));
        phone.wait_for(|e| {
            matches!(e, Event::TransferProgress { transfer_id, incoming: true, done, .. } if *transfer_id == id && *done > 0)
        });
        if n == 2 {
            assert!(phone.engine.stop_group(group.key, true, true));
        } else {
            assert!(phone.engine.stop_transfer(id, true, true));
        }
        assert_eq!(pc.wait_end(n), TransferState::Paused);
    }
    assert_eq!(phone.engine.kept_partials().len(), 3);
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));

    phone.engine.discard_kept(file_key, false);
    assert_eq!(
        phone.engine.kept_partials().len(),
        2,
        "the file's partial went"
    );
    phone.engine.discard_kept(group.key, true);
    assert_eq!(
        phone.engine.kept_partials().len(),
        1,
        "the folder's kept member went"
    );
    assert_eq!(
        std::fs::read_dir(phone.storage.partials()).unwrap().count(),
        1,
        "only the other file's partial is left"
    );
}

/// What a file the PC is sending right now keeps is not discarded, even when its row is deleted
/// at that moment, and the transfer finishes.
#[test]
fn discarding_leaves_a_file_being_received_alone() {
    let host = TestHost::start("F14", Mode::Normal);
    let mut phone = TestPhone::start("f14");
    phone.pair_and_connect(&host);
    let pc = Pc::start(&host);
    let gate = Arc::new(AtomicU64::new(5 * MIB));
    let group = TransferGroup {
        key: random_key(),
        folder: "Docs".into(),
        files: 1,
        bytes: 16 * MIB,
    };
    let key = random_key();
    let doc = data(16 * MIB, 31);
    pc.send(file(1, key, "big.pdf", gated(doc.clone(), 0, &gate)).in_group(group.clone()));
    let id = incoming_id(&offer_of(&mut phone, "Folders/Docs/big.pdf"));
    phone.wait_for(|e| {
        matches!(e, Event::TransferProgress { transfer_id, incoming: true, done, .. } if *transfer_id == id && *done > 0)
    });
    phone.engine.discard_kept(key, false);
    phone.engine.discard_kept(group.key, true);
    assert_eq!(
        phone.engine.kept_partials().len(),
        1,
        "the open file keeps its record"
    );
    gate.store(u64::MAX, Ordering::SeqCst);
    assert_eq!(pc.wait_end(1), TransferState::Done);
    assert!(std::fs::read(phone.storage.root.join("Folders/Docs/big.pdf")).unwrap() == doc);
}
