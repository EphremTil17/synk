//! The session runner under load and failure: cancel safety, full-duplex bulk traffic, interactive
//! latency during a transfer, keepalive and dead-peer detection.

#![expect(
    clippy::unwrap_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

mod common;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::connect_pair;
use synk_core::crypto::{random_bytes, DeviceIdentity};
use synk_core::protocol::control::encode_frame;
use synk_core::protocol::{
    ClipboardTextFrame, ControlFrame, KeyEventFrame, TransferKind, TRANSFER_CHUNK_BYTES,
};
use synk_core::session::transfer::{send_transfer, Offer, TransferReceiver, TransferSink};
use synk_core::session::{Session, SessionEnd, SessionHandles};
use synk_core::transport::{FrameReader, FrameWriter};
use synk_core::{SynkError, SynkResult};
use tokio::io::{duplex, split, AsyncReadExt, AsyncWriteExt};

#[expect(
    clippy::cast_possible_truncation,
    reason = "a random value reduced modulo `n` is below `n`, which fits usize"
)]
fn below(n: usize) -> usize {
    (u64::from_le_bytes(random_bytes::<8>()) % n as u64) as usize
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "`below(n)` is less than `n`, which fits the target type"
)]
fn random_text(max: usize) -> String {
    (0..below(max))
        .map(|_| char::from(b'a' + below(26) as u8))
        .collect()
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "`below(n)` is less than `n`, which fits the target type"
)]
fn random_frame(kind: usize) -> ControlFrame {
    match kind % 14 {
        0 => ControlFrame::Hello {
            device_id: random_text(60),
            device_name: random_text(60),
            udp_port: below(65536) as u16,
            knows_peer: below(2) == 1,
        },
        1 => ControlFrame::PairConfirm {
            accepted: below(2) == 1,
        },
        2 => ControlFrame::PairCommit {
            commitment: random_bytes(),
        },
        3 => ControlFrame::PairNonce {
            nonce: random_bytes(),
        },
        4 => ControlFrame::PairReveal {
            nonce: random_bytes(),
        },
        5 => ControlFrame::KeyEvent(KeyEventFrame {
            text: random_text(2000),
            virtual_key: below(65536) as u16,
            is_down: below(2) == 1,
        }),
        6 => ControlFrame::ClipboardText(ClipboardTextFrame {
            text: random_text(5000),
            sensitive: below(2) == 1,
        }),
        7 => ControlFrame::TransferOffer {
            transfer_id: u64::from_le_bytes(random_bytes()),
            kind: if below(2) == 1 {
                TransferKind::File
            } else {
                TransferKind::ClipboardImage
            },
            name: random_text(200),
            total_bytes: u64::from_le_bytes(random_bytes()),
        },
        8 => ControlFrame::TransferChunk {
            transfer_id: u64::from_le_bytes(random_bytes()),
            offset: u64::from_le_bytes(random_bytes()),
            data: (0..below(TRANSFER_CHUNK_BYTES + 1))
                .map(|_| below(256) as u8)
                .collect(),
        },
        9 => ControlFrame::TransferComplete {
            transfer_id: u64::from_le_bytes(random_bytes()),
            sha256: random_bytes(),
        },
        10 => ControlFrame::TransferResult {
            transfer_id: u64::from_le_bytes(random_bytes()),
            ok: below(2) == 1,
            reason: random_text(200),
        },
        11 => ControlFrame::TransferCancel {
            transfer_id: u64::from_le_bytes(random_bytes()),
        },
        12 => ControlFrame::Ping {
            timestamp_us: u64::from_le_bytes(random_bytes()),
        },
        _ => ControlFrame::Pong {
            timestamp_us: u64::from_le_bytes(random_bytes()),
        },
    }
}

#[tokio::test]
async fn a_thousand_random_frames_arrive_intact_while_recv_is_cancelled_constantly() {
    let frames: Vec<ControlFrame> = (0..1000).map(random_frame).collect();
    let (client, server) = duplex(1500);
    let mut reader = FrameReader::new(server);

    let to_send = frames.clone();
    let writer = tokio::spawn(async move {
        let (_unused, mut w) = split(client);
        for frame in &to_send {
            let bytes = encode_frame(frame).unwrap();
            let mut rest = &bytes[..];
            while !rest.is_empty() {
                let n = (1 + below(1200)).min(rest.len());
                w.write_all(&rest[..n]).await.unwrap();
                rest = &rest[n..];
                if below(4) == 0 {
                    tokio::time::sleep(Duration::from_micros(500)).await;
                }
            }
        }
    });

    let mut cancellations = 0u32;
    for expected in &frames {
        let got = loop {
            tokio::select! {
                received = reader.recv() => break received.unwrap(),
                () = tokio::time::sleep(Duration::from_micros(300)) => cancellations += 1,
            }
        };
        assert_eq!(&got, expected);
    }
    writer.await.unwrap();
    assert!(
        cancellations > 20,
        "recv was cancelled only {cancellations} times"
    );
}

fn start_over_tls(pair: common::Pair) -> (SessionHandles, SessionHandles) {
    let (pr, pw) = pair.phone.into_split();
    let (hr, hw) = pair.host.into_split();
    (Session::start(pr, pw), Session::start(hr, hw))
}

async fn pinned_pair() -> common::Pair {
    let phone = DeviceIdentity::generate("phone").unwrap();
    let host = DeviceIdentity::generate("host").unwrap();
    connect_pair(&phone, &host, true, true).await
}

/// Counts bytes and discards them.
#[derive(Default)]
struct CountingSink {
    bytes: Arc<AtomicU64>,
}

impl TransferSink for CountingSink {
    fn begin(&mut self, _offer: &Offer<'_>) -> SynkResult<()> {
        Ok(())
    }
    fn write(&mut self, data: &[u8]) -> SynkResult<()> {
        self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }
    fn finish(&mut self, _ok: bool) -> SynkResult<()> {
        Ok(())
    }
}

/// Run one side of a bidirectional bulk test: send `total` bytes and receive the peer's, until the
/// peer's result for our transfer and our own receive both succeed.
async fn bulk_side(mut handles: SessionHandles, transfer_id: u64, total: u64) -> (u64, bool) {
    let bulk = handles.bulk.clone();
    let sender = tokio::spawn(async move {
        send_transfer(
            &bulk,
            transfer_id,
            TransferKind::File,
            "bulk.bin",
            tokio::io::repeat(0x5a).take(total),
            total,
            |_| {},
        )
        .await
        .unwrap();
    });

    let received = Arc::new(AtomicU64::new(0));
    let mut receiver = TransferReceiver::new(
        CountingSink {
            bytes: Arc::clone(&received),
        },
        u64::MAX,
        u64::MAX,
    );
    let (mut got_result, mut sent_ok) = (false, false);
    let mut receive_ok = false;
    while !(got_result && receive_ok) {
        let Some(frame) = handles.incoming.recv().await else {
            break;
        };
        match &frame {
            ControlFrame::TransferResult { ok, .. } => {
                got_result = true;
                sent_ok = *ok;
            }
            _ => {
                if let Some(reply) = receiver.handle(&frame) {
                    if matches!(&reply, ControlFrame::TransferResult { ok: true, .. }) {
                        receive_ok = true;
                    }
                    handles.hi.send(reply).await.unwrap();
                }
            }
        }
    }
    sender.await.unwrap();
    (received.load(Ordering::Relaxed), sent_ok && receive_ok)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_20_mib_transfers_in_both_directions_complete() {
    const TOTAL: u64 = 20 * 1024 * 1024;
    let (phone, host) = start_over_tls(pinned_pair().await);
    let both = async { tokio::join!(bulk_side(phone, 1, TOTAL), bulk_side(host, 2, TOTAL)) };
    let ((phone_got, phone_ok), (host_got, host_ok)) =
        tokio::time::timeout(Duration::from_secs(30), both)
            .await
            .expect("both directions must finish, not deadlock");
    assert_eq!((phone_got, host_got), (TOTAL, TOTAL));
    assert!(phone_ok && host_ok);
}

#[tokio::test]
async fn a_key_event_overtakes_a_running_transfer() {
    const TOTAL: u64 = 16 * 1024 * 1024;
    // A pipe smaller than one frame keeps little data in flight between the two writers' queues,
    // so what is measured is the session's priority lane rather than transport buffering.
    let (a, b) = duplex(4096);
    let (ar, aw) = split(a);
    let (br, bw) = split(b);
    let sender_side = Session::start(FrameReader::new(ar), FrameWriter::new(aw));
    let mut receiver_side = Session::start(FrameReader::new(br), FrameWriter::new(bw));

    let bulk = sender_side.bulk.clone();
    let transfer = tokio::spawn(async move {
        send_transfer(
            &bulk,
            9,
            TransferKind::File,
            "big",
            tokio::io::repeat(1).take(TOTAL),
            TOTAL,
            |_| {},
        )
        .await
        .unwrap();
    });

    let chunks_seen = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&chunks_seen);
    let (key_tx, key_rx) = tokio::sync::oneshot::channel();
    let consumer = tokio::spawn(async move {
        let mut key_tx = Some(key_tx);
        let mut saw_complete_before_key = false;
        while let Some(frame) = receiver_side.incoming.recv().await {
            match frame {
                ControlFrame::TransferChunk { .. } => {
                    seen.fetch_add(1, Ordering::SeqCst);
                }
                ControlFrame::TransferComplete { .. } => {
                    saw_complete_before_key |= key_tx.is_some();
                    break;
                }
                ControlFrame::KeyEvent(_) => {
                    let _ = key_tx.take().unwrap().send(seen.load(Ordering::SeqCst));
                }
                _ => {}
            }
        }
        (key_tx.is_none(), saw_complete_before_key)
    });

    while chunks_seen.load(Ordering::SeqCst) < 100 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let at_send = chunks_seen.load(Ordering::SeqCst);
    sender_side
        .hi
        .send(ControlFrame::KeyEvent(KeyEventFrame {
            text: "a".into(),
            virtual_key: 0,
            is_down: true,
        }))
        .await
        .unwrap();
    let at_arrival = key_rx.await.unwrap();
    let overtaken = at_arrival - at_send;
    assert!(
        overtaken <= 2,
        "{overtaken} bulk frames arrived between the send and its arrival"
    );

    transfer.await.unwrap();
    let (got_key, complete_before_key) = consumer.await.unwrap();
    assert!(
        got_key && !complete_before_key,
        "the key event must arrive while the transfer is still running"
    );
}

#[tokio::test]
async fn healthy_pair_measures_rtt_and_never_surfaces_keepalive_frames() {
    let (mut phone, mut host) = start_over_tls(pinned_pair().await);
    let deadline = Instant::now() + Duration::from_secs(4);
    while phone.rtt_us.load(Ordering::Relaxed) == 0 || host.rtt_us.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < deadline, "no RTT measured");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(phone.incoming.try_recv().is_err() && host.incoming.try_recv().is_err());

    let key = ControlFrame::KeyEvent(KeyEventFrame {
        text: "x".into(),
        virtual_key: 8,
        is_down: true,
    });
    phone.hi.send(key.clone()).await.unwrap();
    assert_eq!(host.incoming.recv().await.unwrap(), key);
    assert!(!phone.closed.is_closed() && !host.closed.is_closed());
}

#[tokio::test]
async fn a_peer_that_goes_silent_ends_the_session_with_timeout_within_seven_seconds() {
    let mut pair = pinned_pair().await;
    // Handshake traffic before the split counts as received bytes; it must not count as liveness.
    let nonce = ControlFrame::PairNonce { nonce: [3; 32] };
    pair.host.send(&nonce).await.unwrap();
    assert_eq!(pair.phone.recv().await.unwrap(), nonce);
    let (reader, writer) = pair.phone.into_split();
    let mut mine = Session::start(reader, writer);
    // The other end stays connected but never reads or writes anything again.
    let _paused_peer = pair.host;

    let started = Instant::now();
    let end = tokio::time::timeout(Duration::from_secs(8), mine.closed.wait())
        .await
        .expect("a dead peer must end the session");
    let elapsed = started.elapsed();
    assert!(matches!(&*end, SessionEnd::Timeout), "{end:?}");
    assert!(elapsed < Duration::from_secs(7), "took {elapsed:?}");
    assert!(
        elapsed > Duration::from_secs(6),
        "gave up too early: {elapsed:?}"
    );
    assert!(mine.closed.is_closed());
}

#[tokio::test]
async fn a_large_frame_still_arriving_keeps_the_session_alive() {
    // 9 s to deliver one frame: longer than the 6.5 s dead-peer limit, with no ping behind it.
    let (peer, mine) = duplex(64 * 1024);
    let (mine_read, mine_write) = split(mine);
    let mut session = Session::start(FrameReader::new(mine_read), FrameWriter::new(mine_write));
    let (_peer_read, mut peer_write) = split(peer);
    let text = "x".repeat(90 * 1024);
    let bytes = encode_frame(&ControlFrame::ClipboardText(ClipboardTextFrame {
        text: text.clone(),
        sensitive: false,
    }))
    .unwrap();
    let pieces: Vec<Vec<u8>> = bytes
        .chunks(bytes.len().div_ceil(9))
        .map(<[u8]>::to_vec)
        .collect();
    let trickle = tokio::spawn(async move {
        for piece in pieces {
            peer_write.write_all(&piece).await.unwrap();
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        peer_write
    });

    let frame = tokio::time::timeout(Duration::from_secs(12), session.incoming.recv())
        .await
        .expect("the frame arrives")
        .expect("the session is still running");
    assert!(matches!(frame, ControlFrame::ClipboardText(clip) if clip.text == text));
    assert!(!session.closed.is_closed());
    drop(trickle);
}

#[tokio::test]
async fn closing_or_dropping_ends_the_session_and_tells_the_peer() {
    let (mut phone, mut host) = start_over_tls(pinned_pair().await);
    phone.closed.close();
    assert!(matches!(&*phone.closed.wait().await, SessionEnd::Closed));
    let host_end = tokio::time::timeout(Duration::from_secs(3), host.closed.wait())
        .await
        .unwrap();
    assert!(
        matches!(&*host_end, SessionEnd::Error(SynkError::PeerClosed)),
        "{host_end:?}"
    );
    assert!(
        host.incoming.recv().await.is_none(),
        "incoming closes with the session"
    );

    let (phone, host) = start_over_tls(pinned_pair().await);
    let mut closed = host.closed.clone();
    drop(host);
    assert!(matches!(&*closed.wait().await, SessionEnd::Closed));
    drop(phone);
}

/// `close_notify`, then EOF between two frames, is the peer ending the session on purpose; the closer
/// itself ends with `Closed`.
#[tokio::test]
async fn an_orderly_close_ends_the_peer_with_peer_ended_and_the_closer_with_closed() {
    let (mut phone, mut host) = start_over_tls(pinned_pair().await);
    phone.closed.close_orderly();
    let phone_end = tokio::time::timeout(Duration::from_secs(3), phone.closed.wait())
        .await
        .unwrap();
    assert!(matches!(&*phone_end, SessionEnd::Closed), "{phone_end:?}");
    assert!(
        phone.closed.is_closed(),
        "the supervisor must publish the end"
    );
    let host_end = tokio::time::timeout(Duration::from_secs(3), host.closed.wait())
        .await
        .unwrap();
    assert!(matches!(&*host_end, SessionEnd::PeerEnded), "{host_end:?}");
    assert!(host.closed.is_closed());
    assert!(host.incoming.recv().await.is_none());

    // Frames sent before the close still arrive ahead of the end.
    let (phone, mut host) = start_over_tls(pinned_pair().await);
    phone
        .hi
        .send(ControlFrame::TransferCancel { transfer_id: 9 })
        .await
        .unwrap();
    assert_eq!(
        host.incoming.recv().await,
        Some(ControlFrame::TransferCancel { transfer_id: 9 })
    );
    phone.closed.close_orderly();
    let host_end = tokio::time::timeout(Duration::from_secs(3), host.closed.wait())
        .await
        .unwrap();
    assert!(matches!(&*host_end, SessionEnd::PeerEnded), "{host_end:?}");
}

/// The closer must not reset the connection under the peer's `close_notify`: with the peer still
/// sending, every orderly close ends the peer with `PeerEnded`, never `Error(PeerClosed)`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orderly_closes_under_traffic_always_end_the_peer_with_peer_ended() {
    let mut runs = tokio::task::JoinSet::new();
    for i in 0..60u64 {
        runs.spawn(async move {
            let (phone, host) = start_over_tls(pinned_pair().await);
            let SessionHandles { hi, closed, .. } = host;
            let mut host_closed = closed;
            // The host keeps talking to the phone right up to the close.
            let talker = tokio::spawn(async move {
                for n in 0.. {
                    let frame = ControlFrame::TransferCancel { transfer_id: n };
                    if hi.send(frame).await.is_err() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_micros(200)).await;
                }
            });
            tokio::time::sleep(Duration::from_millis(5 + i % 7)).await;
            let mut phone_closed = phone.closed.clone();
            phone.closed.close_orderly();
            let host_end = tokio::time::timeout(Duration::from_secs(5), host_closed.wait())
                .await
                .unwrap();
            let phone_end = tokio::time::timeout(Duration::from_secs(5), phone_closed.wait())
                .await
                .unwrap();
            talker.abort();
            (i, host_end, phone_end)
        });
    }
    while let Some(done) = runs.join_next().await {
        let (i, host_end, phone_end) = done.unwrap();
        assert!(
            matches!(&*host_end, SessionEnd::PeerEnded),
            "run {i}: {host_end:?}"
        );
        assert!(
            matches!(&*phone_end, SessionEnd::Closed),
            "run {i}: {phone_end:?}"
        );
    }
}

#[tokio::test]
async fn a_connection_dropped_without_close_notify_is_peer_closed() {
    // The whole stream vanishes: no session, no close_notify.
    let pair = pinned_pair().await;
    let (hr, hw) = pair.host.into_split();
    let mut host = Session::start(hr, hw);
    drop(pair.phone);
    let end = tokio::time::timeout(Duration::from_secs(3), host.closed.wait())
        .await
        .unwrap();
    assert!(
        matches!(&*end, SessionEnd::Error(SynkError::PeerClosed)),
        "{end:?}"
    );

    // A stream that ends in the middle of a frame is no clean end either, even without TLS.
    let (mut client, server) = duplex(1024);
    let mut handles = Session::start(
        FrameReader::new(server),
        FrameWriter::new(tokio::io::sink()),
    );
    let bytes = encode_frame(&ControlFrame::Ping { timestamp_us: 1 }).unwrap();
    client.write_all(&bytes[..bytes.len() - 1]).await.unwrap();
    drop(client);
    let end = tokio::time::timeout(Duration::from_secs(3), handles.closed.wait())
        .await
        .unwrap();
    assert!(
        matches!(&*end, SessionEnd::Error(SynkError::PeerClosed)),
        "{end:?}"
    );
}

#[tokio::test]
async fn an_unsendable_frame_is_dropped_without_ending_the_session() {
    let (phone, mut host) = start_over_tls(pinned_pair().await);
    let too_big = ControlFrame::KeyEvent(KeyEventFrame {
        text: "x".repeat(20 * 1024),
        virtual_key: 0,
        is_down: true,
    });
    phone.hi.send(too_big).await.unwrap();
    let fine = ControlFrame::ClipboardText(ClipboardTextFrame {
        text: "ok".into(),
        sensitive: true,
    });
    phone.hi.send(fine.clone()).await.unwrap();
    assert_eq!(host.incoming.recv().await.unwrap(), fine);
    assert!(!phone.closed.is_closed());
}

#[tokio::test]
async fn invalid_bytes_from_the_peer_end_the_session_with_a_protocol_error() {
    let (client, server) = duplex(4096);
    let (sr, sw) = split(server);
    let mut session = Session::start(FrameReader::new(sr), FrameWriter::new(sw));
    let (_cr, mut cw) = split(client);
    cw.write_all(&[0x53, 0x59, 2, 99, 0, 0, 0, 1, 0])
        .await
        .unwrap();
    let end = tokio::time::timeout(Duration::from_secs(2), session.closed.wait())
        .await
        .unwrap();
    assert!(
        matches!(&*end, SessionEnd::Error(SynkError::Protocol(_))),
        "{end:?}"
    );
}
