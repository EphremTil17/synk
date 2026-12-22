//! The phone engine against an in-process host built from `synk-core`, over real loopback sockets.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

#[expect(dead_code, reason = "these tests use only some of the shared helpers")]
mod common;

use std::io::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Mode, TestHost, TestPhone, WAIT};
use synk_core::crypto::{random_bytes as random_key, UdpOpener};
use synk_core::protocol::{ControlFrame, InputState, TransferKind, INPUT_STATE_WIRE_LEN};
use synk_core::sanitize::MAX_CLIPBOARD_IMAGE_BYTES;
use synk_core::transfer::{
    for_receiver, for_sender, Commit, FileSink, Held, IncomingFile, Limits, OutgoingFile,
    TransferReceiver, TransferSender,
};
use synk_core::SynkResult;
use synk_ffi::events::Event;
use synk_ffi::incoming::FILES_OFF;
use synk_ffi::outgoing::OutItem;
use synk_ffi::telemetry::monotonic_nanos;

/// Collects a received transfer in memory.
#[derive(Clone, Default)]
pub struct MemSink {
    pub data: Arc<Mutex<Vec<u8>>>,
}

impl FileSink for MemSink {
    type Partial = ();

    fn begin(&mut self, _: &IncomingFile<'_>) -> SynkResult<((), Option<Held>)> {
        self.data.lock().unwrap().clear();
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
    fn write_at(&mut self, (): &mut (), _: u64, data: &[u8]) -> SynkResult<()> {
        self.data.lock().unwrap().extend_from_slice(data);
        Ok(())
    }
    fn commit(&mut self, (): (), _: u64, done: Commit) {
        done.finish(Ok(()));
    }
    fn abort(&mut self, (): (), _: bool) {
        self.data.lock().unwrap().clear();
    }
    fn discard(&mut self, _: &[u8; 16], _: bool) {}
}

impl common::HostSession {
    /// Receive one transfer the way the Windows host does, and return the result it sent back.
    pub(crate) async fn receive_one_transfer(&mut self, sink: MemSink) -> ControlFrame {
        let (reply_tx, mut replies) = tokio::sync::mpsc::unbounded_channel();
        let limits = Limits {
            max_image_bytes: u64::MAX,
        };
        let on_reply = Arc::new(move |reply| {
            let _ = reply_tx.send(reply);
        });
        let mut receiver = TransferReceiver::new(sink, limits, on_reply, Arc::new(|_| {}));
        loop {
            while let Ok(reply) = replies.try_recv() {
                self.hi.send(reply.clone()).await.unwrap();
                if matches!(reply, ControlFrame::TransferResult { .. }) {
                    return reply;
                }
            }
            let frame = tokio::time::timeout(WAIT, self.incoming.recv())
                .await
                .expect("host timed out waiting for transfer frames")
                .expect("session ended");
            if for_receiver(&frame) {
                receiver.handle(&frame);
            }
        }
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "a pseudo-random byte is the low byte of the generator state"
)]
pub fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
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

/// The file at `path`, as the transfer list hands it to the engine.
fn item(path: &std::path::Path, name: &str) -> OutItem {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    OutItem {
        transfer_id: NEXT.fetch_add(1, Ordering::Relaxed),
        directory: false,
        to_clipboard: false,
        file_key: random_key(),
        name: name.to_owned(),
        uri: path.to_string_lossy().into_owned(),
        size: std::fs::metadata(path).unwrap().len(),
        mtime_ms: 0,
        group: None,
    }
}

pub fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&width.to_be_bytes());
    png.extend_from_slice(&height.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    png
}

/// Receive every datagram the host gets until the socket is quiet for `quiet`.
fn drain_udp(host: &TestHost, opener: &mut UdpOpener, quiet: Duration) -> Vec<(u64, InputState)> {
    host.udp.set_read_timeout(Some(quiet)).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 64];
    while let Ok((len, _)) = host.udp.recv_raw(&mut buf) {
        assert_eq!(len, INPUT_STATE_WIRE_LEN);
        out.push(opener.open(&buf[..len]).unwrap());
    }
    out
}

/// The host's button algorithm from the contract (section 3), returning the edges it emits as
/// `(button index, is_down)`.
#[derive(Default)]
struct HostButtons {
    applied_down: [bool; 3],
    applied_press: [u8; 3],
    highest_seq: u64,
}

impl HostButtons {
    fn apply(&mut self, seq: u64, state: &InputState) -> Vec<(usize, bool)> {
        let mut edges = Vec::new();
        if seq <= self.highest_seq {
            return edges;
        }
        self.highest_seq = seq;
        for b in 0..3 {
            let up = state.buttons >> b & 1 == 0;
            let mut n = state.press[b].wrapping_sub(self.applied_press[b]);
            if n >= 128 {
                n = 0;
            }
            for i in 0..n {
                if self.applied_down[b] {
                    edges.push((b, false));
                }
                edges.push((b, true));
                self.applied_down[b] = true;
                if i + 1 < n || up {
                    edges.push((b, false));
                    self.applied_down[b] = false;
                }
            }
            if n == 0 && self.applied_down[b] && up {
                edges.push((b, false));
                self.applied_down[b] = false;
            }
            self.applied_press[b] = state.press[b];
        }
        edges
    }
}

fn edges_of(packets: &[(u64, InputState)]) -> Vec<(usize, bool)> {
    let mut host = HostButtons::default();
    packets
        .iter()
        .flat_map(|(seq, state)| host.apply(*seq, state))
        .collect()
}

#[test]
fn pairs_moves_the_pointer_clicks_once_and_transfers_a_file() {
    let host = TestHost::start("AC1", Mode::Normal);
    let mut phone = TestPhone::start("ac1");
    phone.pair_and_connect(&host);
    let mut session = host.accept_session();
    assert!(session.outcome.paired_now);
    let mut opener = UdpOpener::new(&session.outcome.udp_key);

    // Pointer motion arrives as an InputState with the sent deltas and wheel.
    assert!(phone
        .engine
        .send_pointer(80, -16, 0, 120, monotonic_nanos(), 0));
    let packets = drain_udp(&host, &mut opener, Duration::from_millis(200));
    let (seq, state) = packets[0];
    assert_eq!(seq, 1);
    assert_eq!(
        (
            state.dx,
            state.dy,
            state.wheel_x,
            state.wheel_y,
            state.buttons
        ),
        (80, -16, 0, 120, 0)
    );

    // A click, whatever subset of its packets the network drops, is exactly one down and one up.
    assert!(phone.engine.set_buttons(1));
    std::thread::sleep(Duration::from_millis(60));
    assert!(phone.engine.set_buttons(0));
    let click = drain_udp(&host, &mut opener, Duration::from_millis(200));
    assert_eq!(
        click.len(),
        6,
        "one immediate packet and two repeats per change"
    );
    let one_click = vec![(0, true), (0, false)];
    assert_eq!(edges_of(&click), one_click);
    assert_eq!(edges_of(&click[1..]), one_click, "first packet dropped");
    assert_eq!(
        edges_of(&click[3..]),
        one_click,
        "every packet of the press dropped"
    );
    assert_eq!(
        edges_of(&click[2..4]),
        vec![(0, true), (0, false)],
        "only a late repeat of the press and the release"
    );

    // A 5 MiB file arrives intact, and the phone reports the PC's verdict.
    let original = random_bytes(5 * 1024 * 1024, 7);
    let path = std::env::temp_dir().join(format!("synk-ffi-it-ac1-{}.bin", std::process::id()));
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&original)
        .unwrap();
    assert!(phone.engine.send_item(item(&path, "big.bin")));

    let sink = MemSink::default();
    let result = host.rt.block_on(session.receive_one_transfer(sink.clone()));
    assert!(
        matches!(result, ControlFrame::TransferResult { ok: true, .. }),
        "{result:?}"
    );
    assert!(*sink.data.lock().unwrap() == original);

    let status =
        phone.wait_for(|e| matches!(e, Event::TransferStatus { state, .. } if *state != "active"));
    let Event::TransferStatus {
        file_name, state, ..
    } = status
    else {
        unreachable!()
    };
    assert_eq!((file_name.as_str(), state), ("big.bin", "done"));
    assert!(
        phone.seen.iter().any(|e| matches!(e, Event::TransferProgress { total, .. } if *total == original.len() as u64)),
        "progress is reported while streaming"
    );
    let _ = std::fs::remove_file(path);

    // The snapshot reports the connection and the pointer telemetry.
    let snapshot = phone.engine.snapshot();
    assert_eq!(snapshot.connected_host.as_deref(), Some("AC1"));
    assert_eq!(snapshot.connected_ip.as_deref(), Some("127.0.0.1"));
    assert!(snapshot.telemetry.packets_sent >= 7);
    assert_eq!(snapshot.trusted_hosts.len(), 1);
}

/// A33 (Decision 24): a file the transfer list marks for the PC's clipboard (a single image
/// shared to Synk) is offered with the mark; an unmarked one, the same picture picked with Send
/// files, is not.
#[test]
fn only_a_marked_item_is_offered_for_the_clipboard() {
    let host = TestHost::start("AC24", Mode::Normal);
    let mut phone = TestPhone::start("ac24");
    phone.pair_and_connect(&host);
    let mut session = host.accept_session();
    let path = std::env::temp_dir().join(format!("synk-ffi-it-ac24-{}.jpg", std::process::id()));
    std::fs::write(&path, random_bytes(1000, 24)).unwrap();
    let shared = OutItem {
        to_clipboard: true,
        ..item(&path, "shared.jpg")
    };
    assert!(phone.engine.send_item(shared));
    assert!(phone.engine.send_item(item(&path, "picked.jpg")));
    let marks = host.rt.block_on(async {
        let mut marks = Vec::new();
        while marks.len() < 2 {
            let frame = tokio::time::timeout(WAIT, session.incoming.recv())
                .await
                .expect("no offer")
                .expect("session ended");
            if let ControlFrame::TransferOffer {
                name, to_clipboard, ..
            } = frame
            {
                marks.push((name, to_clipboard));
            }
        }
        marks
    });
    assert_eq!(
        marks,
        [
            ("shared.jpg".to_owned(), true),
            ("picked.jpg".to_owned(), false)
        ]
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn a_trusted_host_reconnects_without_a_prompt() {
    let host = TestHost::start("AC1b", Mode::Normal);
    let mut phone = TestPhone::start("ac1b");
    phone.pair_and_connect(&host);
    // Kept: dropped, it would hang up before the phone does.
    let _session = host.accept_session();

    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    phone.seen.clear();

    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    assert!(!host.accept_session().outcome.paired_now);
    assert!(phone
        .seen
        .iter()
        .all(|e| !matches!(e, Event::PairingPrompt { .. })));
}

#[test]
fn an_untrusted_host_is_refused_outside_pairing_mode() {
    let host = TestHost::start("AC1c", Mode::Normal);
    let mut phone = TestPhone::start("ac1c");
    phone.engine.connect("127.0.0.1", host.control_port, false);
    let error = phone.wait_for(|e| matches!(e, Event::Error { .. }));
    assert!(
        matches!(
            error,
            Event::Error {
                code: "peer_mismatch",
                ..
            }
        ),
        "{error:?}"
    );
    phone.wait_for(|e| {
        matches!(
            e,
            Event::Disconnected {
                code: "peer_mismatch",
                ..
            }
        )
    });
    assert!(phone.engine.snapshot().connected_host.is_none());
}

fn wait_refusal(phone: &mut TestPhone) -> (&'static str, String) {
    let error = phone.wait_for(|e| matches!(e, Event::Error { .. }));
    let Event::Error { code, message, .. } = error else {
        unreachable!()
    };
    phone.wait_for(|e| {
        matches!(
            e,
            Event::Disconnected {
                code: "rejected",
                ..
            }
        )
    });
    (code, message)
}

#[test]
fn a_0_4_0_pc_that_closes_without_answering_reports_io() {
    let host = TestHost::start("AC1old", Mode::CloseAfterHelloHeader);
    let mut phone = TestPhone::start("ac1old");
    phone.engine.connect("127.0.0.1", host.control_port, true);
    let error = phone.wait_for(|e| matches!(e, Event::Error { .. }));
    assert!(
        matches!(error, Event::Error { code: "io", .. }),
        "a 0.4.0 PC closes without answering and must map to io, got {error:?}"
    );
}

#[test]
fn pairing_with_a_pc_that_is_not_in_pairing_mode_is_pairing_closed() {
    let host = TestHost::start("AC1p", Mode::Normal);
    host.pairing_open.store(false, Ordering::Relaxed);
    let mut phone = TestPhone::start("ac1p");
    phone.engine.connect("127.0.0.1", host.control_port, true);
    assert_eq!(
        wait_refusal(&mut phone),
        (
            "pairing_closed",
            "Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone."
                .to_owned()
        )
    );
    assert!(phone.engine.snapshot().trusted_hosts.is_empty());
}

#[test]
fn a_pc_that_forgot_this_phone_is_handshake_rejected_even_when_pairing_again() {
    let host = TestHost::start("AC1fg", Mode::Normal);
    let mut phone = TestPhone::start("ac1fg");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    host.pairing_open.store(false, Ordering::Relaxed);
    host.trusted.lock().unwrap().clear();
    let forgotten = (
        "handshake_rejected",
        "This PC no longer trusts this phone. Pair again.".to_owned(),
    );
    for pairing_mode in [false, true] {
        phone.seen.clear();
        phone
            .engine
            .connect("127.0.0.1", host.control_port, pairing_mode);
        assert_eq!(wait_refusal(&mut phone), forgotten, "{pairing_mode}");
    }
}

#[test]
fn host_notices_reach_kotlin_once_per_change_and_versions_are_known() {
    let host = TestHost::start("AC1n", Mode::Normal);
    let mut phone = TestPhone::start("ac1n");
    phone.pair_and_connect(&host);
    let session = host.accept_session();
    assert_eq!(session.outcome.peer_app_version, synk_core::APP_VERSION);
    assert!(phone.seen.iter().any(|e| matches!(
        e,
        Event::Connected { host_app_version, .. } if host_app_version == synk_core::APP_VERSION
    )));
    let snapshot = phone.engine.snapshot();
    assert_eq!(
        (snapshot.app_version, snapshot.build_commit),
        (synk_core::APP_VERSION, synk_core::BUILD_COMMIT)
    );
    for (input_block, helper_on) in [(1, false), (1, false), (7, false), (2, false), (0, true)] {
        session
            .hi
            .try_send(ControlFrame::HostNotice {
                input_block,
                helper_on,
            })
            .unwrap();
    }
    phone.wait_for(|e| {
        matches!(
            e,
            Event::HostNotice {
                input_block: 0,
                helper_on: true
            }
        )
    });
    let notices: Vec<(u8, bool)> = phone
        .seen
        .iter()
        .filter_map(|e| match e {
            Event::HostNotice {
                input_block,
                helper_on,
            } => Some((*input_block, *helper_on)),
            _ => None,
        })
        .collect();
    assert_eq!(notices, [(1, false), (2, false), (0, true)]);
    for open in [true, false] {
        let tip = ControlFrame::NotepadTip { open };
        session.hi.try_send(tip).unwrap();
        phone.wait_for(|e| matches!(e, Event::NotepadTip { open: o } if *o == open));
    }
}

#[test]
fn declining_the_code_ends_the_attempt_and_closes_the_prompt() {
    let host = TestHost::start("AC1d", Mode::Normal);
    let mut phone = TestPhone::start("ac1d");
    phone.engine.connect("127.0.0.1", host.control_port, true);
    phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));
    phone.engine.respond_pairing(false);
    phone.wait_for(|e| matches!(e, Event::PairingResolved));
    let error = phone.wait_for(|e| matches!(e, Event::Error { .. }));
    assert!(
        matches!(
            error,
            Event::Error {
                code: "pairing_failed",
                ..
            }
        ),
        "{error:?}"
    );
    assert!(
        phone.engine.snapshot().trusted_hosts.is_empty(),
        "nothing is pinned"
    );
}

#[test]
fn a_newer_connect_replaces_the_old_session_and_the_old_teardown_cannot_touch_it() {
    let host_a = TestHost::start("AC2-A", Mode::Normal);
    let host_b = TestHost::start("AC2-B", Mode::Normal);
    let mut phone = TestPhone::start("ac2");
    phone.pair_and_connect(&host_a);
    let session_a = host_a.accept_session();

    phone.engine.connect("127.0.0.1", host_b.control_port, true);
    // The old session is reported switched (this phone chose another PC), before the new one is announced.
    phone.wait_for(|e| {
        matches!(
            e,
            Event::Disconnected {
                code: "switched",
                ..
            }
        )
    });
    phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));
    phone.engine.respond_pairing(true);
    phone.wait_for(|e| matches!(e, Event::Connected { host_name, .. } if host_name == "AC2-B"));
    let session_b = host_b.accept_session();

    // A's connection really is gone, and its teardown has completed on the host side.
    host_a.rt.block_on(async {
        let mut closed = session_a.closed.clone();
        tokio::time::timeout(WAIT, closed.wait())
            .await
            .expect("A was not closed");
    });
    std::thread::sleep(Duration::from_millis(200));

    // B is untouched: pointer, control frames and the snapshot all still work.
    let mut opener = UdpOpener::new(&session_b.outcome.udp_key);
    assert!(phone.engine.send_pointer(8, 8, 0, 0, monotonic_nanos(), 0));
    assert_eq!(
        drain_udp(&host_b, &mut opener, Duration::from_millis(200)).len(),
        1
    );
    assert!(phone.engine.send_virtual_key(0x0D, true));
    assert_eq!(
        phone.engine.snapshot().connected_host.as_deref(),
        Some("AC2-B")
    );
    let mut session_b = session_b;
    let frame = host_b
        .rt
        .block_on(async { tokio::time::timeout(WAIT, session_b.incoming.recv()).await })
        .unwrap()
        .unwrap();
    assert!(matches!(frame, ControlFrame::KeyEvent(k) if k.virtual_key == 0x0D));
    assert!(phone.seen.iter().all(|e| !matches!(
        e,
        Event::Disconnected {
            code: "error" | "timeout",
            ..
        }
    )));
}

#[test]
fn replacing_an_attempt_that_is_still_handshaking_leaves_only_the_new_one() {
    let stalled = TestHost::start("AC2-stall", Mode::StallBeforeHello);
    let host = TestHost::start("AC2-real", Mode::Normal);
    let mut phone = TestPhone::start("ac2b");
    phone
        .engine
        .connect("127.0.0.1", stalled.control_port, true);
    std::thread::sleep(Duration::from_millis(300));
    phone.pair_and_connect(&host);
    host.accept_session();
    assert_eq!(
        phone.engine.snapshot().connected_host.as_deref(),
        Some("AC2-real")
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        phone
            .seen
            .iter()
            .all(|e| !matches!(e, Event::Disconnected { .. } | Event::Error { .. })),
        "{:?}",
        phone.seen
    );
}

#[test]
fn a_host_that_stops_responding_is_detected_within_seven_seconds() {
    let host = TestHost::start("AC3", Mode::Normal);
    let mut phone = TestPhone::start("ac3");
    phone.engine.connect("127.0.0.1", host.proxy_port, true);
    phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));
    phone.engine.respond_pairing(true);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let _session = host.accept_session();

    // Let keepalive traffic flow once, then hang the host without closing anything.
    std::thread::sleep(Duration::from_millis(500));
    host.freeze.store(true, Ordering::Relaxed);
    let frozen_at = Instant::now();
    let event = phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    assert!(
        matches!(
            event,
            Event::Disconnected {
                code: "timeout",
                ..
            }
        ),
        "{event:?}"
    );
    assert!(
        frozen_at.elapsed() < Duration::from_secs(7),
        "{:?}",
        frozen_at.elapsed()
    );
    assert!(phone.engine.snapshot().connected_host.is_none());
    assert!(!phone.engine.send_pointer(1, 1, 0, 0, monotonic_nanos(), 0));
}

#[test]
fn disconnect_cancels_an_in_flight_transfer_and_forget_ends_the_session() {
    let host = TestHost::start("AC2c", Mode::Normal);
    let mut phone = TestPhone::start("ac2c");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();

    // The host never drains `incoming`, so a large file stays in flight.
    let path = std::env::temp_dir().join(format!("synk-ffi-it-cancel-{}.bin", std::process::id()));
    std::fs::write(&path, random_bytes(64 * 1024 * 1024, 3)).unwrap();
    assert!(phone.engine.send_item(item(&path, "huge.bin")));
    std::thread::sleep(Duration::from_millis(300));
    phone.engine.disconnect();
    let status =
        phone.wait_for(|e| matches!(e, Event::TransferStatus { state, .. } if *state != "active"));
    assert!(
        matches!(status, Event::TransferStatus { state: "failed", ref reason, .. } if reason == "disconnected"),
        "{status:?}"
    );
    let closed = Instant::now();
    while phone.storage.reading.load(Ordering::SeqCst) > 0 {
        assert!(
            closed.elapsed() < WAIT,
            "the file being sent was never closed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = std::fs::remove_file(path);

    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let host_id = phone.engine.snapshot().trusted_hosts[0].device_id.clone();
    phone.engine.forget_host(&host_id).unwrap();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    assert!(phone.engine.snapshot().trusted_hosts.is_empty());
    assert!(!phone.engine.send_pointer(1, 1, 0, 0, monotonic_nanos(), 0));
}

#[test]
fn incoming_images_that_are_not_acceptable_are_refused_and_the_session_survives() {
    let host = TestHost::start("AC4", Mode::Normal);
    let mut phone = TestPhone::start("ac4");
    phone.pair_and_connect(&host);
    let mut session = host.accept_session();

    // Not an image at all, and a JPEG: only PNG is accepted.
    let refused = offer_image(&host, &mut session, 1, &random_bytes(2048, 1));
    assert!(
        matches!(refused, ControlFrame::TransferResult { ok: false, .. }),
        "{refused:?}"
    );
    let refused = offer_image(
        &host,
        &mut session,
        2,
        b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00 plus some more bytes",
    );
    assert!(
        matches!(refused, ControlFrame::TransferResult { ok: false, .. }),
        "{refused:?}"
    );

    // A PNG header that claims 20000 x 20000 pixels.
    let refused = offer_image(&host, &mut session, 3, &png_header(20_000, 20_000));
    assert!(
        matches!(refused, ControlFrame::TransferResult { ok: false, .. }),
        "{refused:?}"
    );

    // Over the size cap: refused from the offer alone, before any data.
    host.rt.block_on(async {
        session
            .bulk
            .send(synk_core::session::BulkItem::Frame(ControlFrame::TransferOffer {
                transfer_id: 4,
                kind: TransferKind::ClipboardImage,
                to_clipboard: false,
                file_key: random_key(),
                name: "huge".into(),
                size: MAX_CLIPBOARD_IMAGE_BYTES as u64 + 1,
                mtime_ms: 0,
                group: None,
            }))
            .await
            .unwrap();
        let refused = result_for(&mut session, 4, None).await;
        assert!(matches!(refused, ControlFrame::TransferResult { ok: false, ref reason, .. } if reason == "size over limit"), "{refused:?}");
    });

    // With receiving files switched off a file offer is refused, and says why.
    phone.engine.set_files_receive(false);
    host.rt.block_on(async {
        session
            .bulk
            .send(synk_core::session::BulkItem::Frame(
                ControlFrame::TransferOffer {
                    transfer_id: 5,
                    kind: TransferKind::File,
                    to_clipboard: false,
                    file_key: random_key(),
                    name: "a.txt".into(),
                    size: 4,
                    mtime_ms: 0,
                    group: None,
                },
            ))
            .await
            .unwrap();
        let refused = result_for(&mut session, 5, None).await;
        assert!(
            matches!(refused, ControlFrame::TransferResult { ok: false, ref reason, .. } if reason == FILES_OFF),
            "{refused:?}"
        );
    });
    phone.engine.set_files_receive(true);

    // With receiving switched off even a valid PNG is refused.
    phone.engine.set_clipboard_receive(false);
    let refused = offer_image(&host, &mut session, 6, &png_header(8, 8));
    assert!(
        matches!(refused, ControlFrame::TransferResult { ok: false, ref reason, .. } if reason.contains("receive disabled")),
        "{refused:?}"
    );
    host.rt.block_on(async {
        session
            .hi
            .send(ControlFrame::ClipboardText(
                synk_core::protocol::ClipboardTextFrame {
                    text: "ignored".into(),
                    sensitive: false,
                },
            ))
            .await
            .unwrap();
    });
    assert!(
        phone
            .try_wait_for(Duration::from_millis(300), |e| matches!(
                e,
                Event::IncomingClipboardImage { .. } | Event::IncomingClipboardText { .. }
            ))
            .is_none(),
        "nothing may reach the UI while receiving is off"
    );
    phone.engine.set_clipboard_receive(true);

    // Positive control: with receiving on, a sane PNG lands as a file and the text arrives.
    let good = png_header(8, 8);
    let accepted = offer_image(&host, &mut session, 7, &good);
    assert!(
        matches!(accepted, ControlFrame::TransferResult { ok: true, .. }),
        "{accepted:?}"
    );
    let Event::IncomingClipboardImage { path } =
        phone.wait_for(|e| matches!(e, Event::IncomingClipboardImage { .. }))
    else {
        unreachable!()
    };
    assert_eq!(std::fs::read(&path).unwrap(), good);
    assert!(path.starts_with(phone.cache_dir.join("clipboard").to_str().unwrap()));
    host.rt.block_on(async {
        session
            .hi
            .send(ControlFrame::ClipboardText(
                synk_core::protocol::ClipboardTextFrame {
                    text: "from the PC".into(),
                    sensitive: true,
                },
            ))
            .await
            .unwrap();
    });
    let text = phone.wait_for(|e| matches!(e, Event::IncomingClipboardText { .. }));
    assert_eq!(
        text,
        Event::IncomingClipboardText {
            text: "from the PC".into(),
            sensitive: true
        }
    );

    // The session never went down.
    assert_eq!(
        phone.engine.snapshot().connected_host.as_deref(),
        Some("AC4")
    );
    assert!(phone.engine.send_key_text("still here"));
    assert!(phone
        .seen
        .iter()
        .all(|e| !matches!(e, Event::Disconnected { .. })));
    assert_eq!(
        phone.storage.calls(),
        [],
        "clipboard images never touch the file storage"
    );
}

/// Send `bytes` as an image offer from the host and return the phone's result for it.
fn offer_image(
    host: &TestHost,
    session: &mut common::HostSession,
    id: u64,
    bytes: &[u8],
) -> ControlFrame {
    host.rt.block_on(async {
        let sender = TransferSender::start(session.bulk.clone(), Arc::new(|_| {}));
        let image = OutgoingFile::file(
            id,
            TransferKind::ClipboardImage,
            random_key(),
            "img",
            Arc::new(bytes.to_vec()),
        );
        assert!(sender.send(image));
        result_for(session, id, Some(&sender)).await
    })
}

/// The first `TransferResult` for `id` the phone has sent to the host. Other answers go to
/// `sender`, the host's sender, when there is one.
async fn result_for(
    session: &mut common::HostSession,
    id: u64,
    sender: Option<&TransferSender>,
) -> ControlFrame {
    loop {
        let frame = tokio::time::timeout(WAIT, session.incoming.recv())
            .await
            .expect("no result from the phone")
            .expect("session ended");
        if matches!(&frame, ControlFrame::TransferResult { transfer_id, .. } if *transfer_id == id)
        {
            return frame;
        }
        if let Some(sender) = sender.filter(|_| for_sender(&frame)) {
            sender.handle(frame);
        }
    }
}

#[test]
fn text_and_key_frames_reach_the_host_and_bad_input_is_refused() {
    let host = TestHost::start("AC1e", Mode::Normal);
    let mut phone = TestPhone::start("ac1e");
    phone.pair_and_connect(&host);
    let mut session = host.accept_session();

    assert!(phone.engine.send_key_text("héllo"));
    assert!(phone.engine.send_clipboard_text("secret".to_owned(), true));
    assert!(!phone
        .engine
        .send_clipboard_text("bad\0text".to_owned(), false));
    host.rt.block_on(async {
        let first = session.incoming.recv().await.unwrap();
        assert!(matches!(first, ControlFrame::KeyEvent(k) if k.text == "héllo" && k.is_down));
        let second = session.incoming.recv().await.unwrap();
        assert!(
            matches!(second, ControlFrame::ClipboardText(c) if c.text == "secret" && c.sensitive)
        );
    });
}

#[test]
fn connecting_again_while_the_prompt_is_open_closes_the_first_prompt() {
    let host = TestHost::start("AC6", Mode::Normal);
    let mut phone = TestPhone::start("ac6");
    phone.engine.connect("127.0.0.1", host.control_port, true);
    phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));

    phone.engine.connect("127.0.0.1", host.control_port, true);
    // The dialog for the replaced attempt closes before the new attempt opens its own.
    phone.wait_for(|e| matches!(e, Event::PairingResolved));
    phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. }));
    phone.engine.respond_pairing(true);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    assert!(host.accept_session().outcome.paired_now);
    assert_eq!(phone.engine.snapshot().trusted_hosts.len(), 1);
}

#[test]
fn a_host_that_closes_the_session_properly_is_reported_as_host_closed() {
    let host = TestHost::start("AC1f", Mode::Normal);
    let mut phone = TestPhone::start("ac1f");
    phone.pair_and_connect(&host);
    let session = host.accept_session();
    phone.seen.clear();

    session.closed.close_orderly();
    let event = phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    assert_eq!(
        event,
        Event::Disconnected {
            generation: None,
            reason: "the PC ended the connection".into(),
            code: "host_closed"
        }
    );
    assert_eq!(phone.seen, [event], "that one event and nothing else");
    assert!(phone.engine.snapshot().connected_host.is_none());
}

#[test]
fn a_host_that_just_drops_the_connection_is_reported_as_an_error() {
    let host = TestHost::start("AC1g", Mode::Normal);
    let mut phone = TestPhone::start("ac1g");
    phone.pair_and_connect(&host);
    let session = host.accept_session();

    session.closed.close();
    let event = phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    assert!(
        matches!(event, Event::Disconnected { code: "error", .. }),
        "{event:?}"
    );
}

#[test]
fn a_pinned_phone_that_meets_another_certificate_reports_peer_mismatch() {
    let host = TestHost::start("AC1h", Mode::Normal);
    let mut phone = TestPhone::start("ac1h");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    phone.seen.clear();

    // Another PC (a different certificate) answers where the paired one was.
    let impostor = TestHost::start("AC1h-other", Mode::Normal);
    let generation =
        phone
            .engine
            .connect_with_intent("127.0.0.1", impostor.control_port, false, false);
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    let message = "this PC's identity changed, or it is not the PC you paired with";
    assert_eq!(
        phone.seen,
        [
            Event::Error {
                generation,
                code: "peer_mismatch",
                message: message.into()
            },
            Event::Disconnected {
                generation: Some(generation),
                reason: message.into(),
                code: "peer_mismatch"
            },
        ]
    );
    assert!(phone.engine.snapshot().connected_host.is_none());
    assert_eq!(
        phone.engine.snapshot().trusted_hosts.len(),
        1,
        "the pin stays"
    );
}

#[test]
fn a_host_without_an_input_port_fails_the_connect_and_nothing_is_pinned() {
    let host = TestHost::start("AC1i", Mode::NoInputPort);
    let mut phone = TestPhone::start("ac1i");
    phone.engine.connect("127.0.0.1", host.control_port, true);
    let error = phone.wait_for(|e| matches!(e, Event::Error { .. }));
    assert!(
        matches!(
            error,
            Event::Error {
                code: "protocol",
                ..
            }
        ),
        "{error:?}"
    );
    assert!(
        phone
            .seen
            .iter()
            .all(|e| !matches!(e, Event::PairingPrompt { .. } | Event::Connected { .. })),
        "no code was shown: {:?}",
        phone.seen
    );
    assert!(phone.engine.snapshot().trusted_hosts.is_empty());
}

#[test]
fn forgetting_a_host_that_changed_its_device_id_still_ends_the_session() {
    let host = TestHost::start("AC2d", Mode::Normal);
    let mut phone = TestPhone::start("ac2d");
    phone.pair_and_connect(&host);
    let _first = host.accept_session();
    let paired_id = phone.engine.snapshot().trusted_hosts[0].device_id.clone();
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));

    // The PC lost its config: same certificate, new device id.
    *host.device_id.lock().unwrap() = "host-regenerated".into();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let _second = host.accept_session();
    assert_eq!(
        phone.engine.snapshot().trusted_hosts[0].device_id,
        paired_id,
        "the pin keeps the id from pairing"
    );

    phone.engine.forget_host(&paired_id).unwrap();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    assert!(phone.engine.snapshot().connected_host.is_none());
    assert!(!phone.engine.send_pointer(1, 1, 0, 0, monotonic_nanos(), 0));
}

/// A PC that lost its config keeps its certificate but announces a new device id: `Connected` still
/// names it by the id the phone has pinned, which is the one the phone looks its last PC up by.
#[test]
fn connected_names_the_pinned_id_of_a_host_that_changed_its_device_id() {
    let host = TestHost::start("AC2f", Mode::Normal);
    let mut phone = TestPhone::start("ac2f");
    phone.pair_and_connect(&host);
    let _first = host.accept_session();
    let paired_id = phone.engine.snapshot().trusted_hosts[0].device_id.clone();
    let connected_id = |phone: &TestPhone| match phone.seen.last() {
        Some(Event::Connected { host_id, .. }) => host_id.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(connected_id(&phone), paired_id, "a PC paired just now");
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));

    *host.device_id.lock().unwrap() = "host-regenerated".into();
    phone.engine.connect("127.0.0.1", host.control_port, false);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let _second = host.accept_session();
    assert_eq!(connected_id(&phone), paired_id, "the same PC with a new id");
}

/// The PC removed this phone and is open for pairing another one: an attempt that is not a pairing
/// is refused before the code check, so neither side shows a code. Pairing again still works.
#[test]
fn only_a_pairing_attempt_starts_the_code_check() {
    let host = TestHost::start("AC2g", Mode::Normal);
    let mut phone = TestPhone::start("ac2g");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();
    phone.engine.disconnect();
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    host.trusted.lock().unwrap().clear();

    for user_initiated in [false, true] {
        phone
            .engine
            .connect_with_intent("127.0.0.1", host.control_port, false, user_initiated);
        let event =
            phone.wait_for(|e| matches!(e, Event::PairingPrompt { .. } | Event::Error { .. }));
        assert!(
            matches!(
                event,
                Event::Error {
                    code: "handshake_rejected",
                    ..
                }
            ),
            "user_initiated = {user_initiated}: {event:?}"
        );
        phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    }

    phone.pair_and_connect(&host);
    assert!(host.accept_session().outcome.paired_now);
}

#[test]
fn forgetting_a_host_ends_the_session_even_when_the_trust_file_cannot_be_saved() {
    let host = TestHost::start("AC2e", Mode::Normal);
    let mut phone = TestPhone::start("ac2e");
    phone.pair_and_connect(&host);
    let _session = host.accept_session();
    let id = phone.engine.snapshot().trusted_hosts[0].device_id.clone();

    let file = phone.data_dir.join("trusted_hosts.json");
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    assert!(phone.engine.forget_host(&id).is_err());
    phone.wait_for(|e| matches!(e, Event::Disconnected { code: "user", .. }));
    assert!(phone.engine.snapshot().connected_host.is_none());
}

#[test]
fn typed_text_of_any_length_reaches_the_host_whole_and_in_order() {
    let host = TestHost::start("AC1j", Mode::Normal);
    let mut phone = TestPhone::start("ac1j");
    phone.pair_and_connect(&host);
    let mut session = host.accept_session();

    let text = format!("{}{}", "é".repeat(5000), "😀".repeat(2000));
    assert!(phone.engine.send_key_text(&text));
    let mut received = String::new();
    host.rt.block_on(async {
        while received.len() < text.len() {
            let frame = tokio::time::timeout(WAIT, session.incoming.recv())
                .await
                .expect("the rest of the text never arrived")
                .unwrap();
            let ControlFrame::KeyEvent(key) = frame else {
                panic!("unexpected frame {frame:?}")
            };
            assert!(key.is_down && key.virtual_key == 0);
            assert!(
                !key.text.is_empty() && key.text.len() <= 4096,
                "{}",
                key.text.len()
            );
            received.push_str(&key.text);
        }
    });
    assert_eq!(received, text);
    assert!(
        phone.engine.send_virtual_key(0x0D, true),
        "the session is fine"
    );
}

#[test]
fn host_busy_emits_contract_error_and_takeover_sets_bit_0_and_replaced_on_old_phone() {
    let host = TestHost::start("Office PC", Mode::BusyAutomatic);
    let mut phone = TestPhone::start("ac34-busy");

    // Automatic connect (user_initiated = false): host sends HostBusy("Pixel A") and closes.
    // Engine emits Error { code: "host_busy", message } with no bogus Connected event.
    let generation = phone
        .engine
        .connect_with_intent("127.0.0.1", host.control_port, true, false);
    phone.wait_for(
        |e| matches!(e, Event::PairingPrompt { generation: id, .. } if *id == generation),
    );
    phone.engine.respond_pairing(true);
    let ev = phone.wait_for(|e| matches!(e, Event::Error { .. } | Event::Connected { .. }));
    assert_eq!(
        ev,
        Event::Error {
            generation,
            code: "host_busy",
            message: "Office PC is connected to Pixel A. Tap Connect to switch.".into(),
        }
    );
    assert!(phone.engine.snapshot().connected_host.is_none());

    // User-initiated connect (user_initiated = true): sets Hello.features bit 0 and succeeds.
    phone
        .engine
        .connect_with_intent("127.0.0.1", host.control_port, false, true);
    phone.wait_for(|e| matches!(e, Event::Connected { .. }));
    let session = host.accept_session();
    assert_ne!(
        session.outcome.peer_features & synk_core::protocol::FEATURE_USER_INITIATED,
        0,
        "user-initiated connect must set Hello.features bit 0"
    );

    // Another phone takes over while this session is live: host sends HostBusy + close_notify,
    // and this phone emits Disconnected { code: "replaced" }.
    session.closed.close_orderly_with(ControlFrame::HostBusy {
        peer_name: "Pixel C".into(),
    });
    let disc = phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    assert!(
        matches!(
            disc,
            Event::Disconnected {
                code: "replaced",
                ..
            }
        ),
        "expected Disconnected(replaced), got {disc:?}"
    );
}

/// AC-47 (R2-9): a PC that closes right after the handshake, before any frame (it removed this
/// phone while the handshake was in flight), is reported as no longer trusting this phone, the
/// way a PC that refuses it in TLS is, for automatic and user-started connects alike; the phone
/// never shows `Connected`.
#[test]
fn a_pc_that_closes_right_after_the_handshake_no_longer_trusts_this_phone() {
    let host = TestHost::start("Office PC", Mode::RefuseKnownAfterHandshake);
    let mut phone = TestPhone::start("ac47-refused");
    phone.pair_and_connect(&host);
    host.accept_session().closed.close();
    phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
    host.pairing_open.store(false, Ordering::Relaxed);

    for user_initiated in [false, true] {
        phone
            .engine
            .connect_with_intent("127.0.0.1", host.control_port, false, user_initiated);
        let ev = phone.wait_for(|e| matches!(e, Event::Error { .. } | Event::Connected { .. }));
        assert!(
            matches!(
                ev,
                Event::Error {
                    code: "handshake_rejected",
                    ..
                }
            ),
            "user_initiated = {user_initiated}: {ev:?}"
        );
        let disc = phone.wait_for(|e| matches!(e, Event::Disconnected { .. }));
        assert!(
            matches!(
                disc,
                Event::Disconnected {
                    code: "rejected",
                    ..
                }
            ),
            "{disc:?}"
        );
    }
}
