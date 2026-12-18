//! End-to-end tests over real loopback sockets: the shared handshake and SAS pairing, a pinned
//! reconnect, the session runner, the encrypted UDP input stream, and an image transfer through the
//! sanitizer. Each stage uses the same `synk-core` code both platforms call; what the stages do not
//! cover (Win32 injection, Android JNI, real Wi-Fi) is outside `synk-core`.
#![cfg(feature = "image-sanitize")]
#![expect(
    clippy::unwrap_used,
    reason = "integration-test helpers: a failed unwrap is a failed test"
)]

mod common;

use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{connect_pair, ScriptedPrompt};
use image::{ImageFormat, Rgba, RgbaImage};
use synk_core::crypto::{build_client_config, build_server_config, DeviceIdentity, PeerTrustMode};
use synk_core::protocol::{ClipboardTextFrame, ControlFrame, InputState, TransferKind};
use synk_core::sanitize::{
    detect_image_magic, sanitize_clipboard_image, sanitize_relpath, DetectedImageFormat,
    MAX_CLIPBOARD_IMAGE_BYTES,
};
use synk_core::session::{handshake, LocalInfo, Role, Session};
use synk_core::transfer::{
    for_receiver, Commit, FileSink, Held, IncomingFile, Limits, OutgoingFile, TransferReceiver,
    TransferSender,
};
use synk_core::transport::{
    accept_mtls, connect_mtls, UdpInputReceiver, UdpInputSender, UdpOpener, UdpReject,
};
use synk_core::{SynkError, SynkResult};
use tokio::net::TcpListener;

/// Collects a transfer in memory and publishes it only when it is committed.
#[derive(Clone, Default)]
struct ImageSink {
    committed: Arc<Mutex<Option<Vec<u8>>>>,
}

impl FileSink for ImageSink {
    type Partial = Vec<u8>;

    fn begin(&mut self, file: &IncomingFile<'_>) -> SynkResult<(Vec<u8>, Option<Held>)> {
        assert_eq!(file.kind, TransferKind::ClipboardImage);
        Ok((Vec::new(), None))
    }
    fn make_dir(&mut self, _dir: &IncomingFile<'_>) -> SynkResult<()> {
        unreachable!()
    }
    fn group_folder(&mut self, _key: &[u8; 16], folder: &str) -> SynkResult<String> {
        Ok(folder.to_owned())
    }
    fn truncate(&mut self, partial: &mut Vec<u8>, _len: u64) -> SynkResult<()> {
        partial.clear();
        Ok(())
    }
    fn write_at(&mut self, partial: &mut Vec<u8>, _offset: u64, data: &[u8]) -> SynkResult<()> {
        partial.extend_from_slice(data);
        Ok(())
    }
    fn commit(&mut self, partial: Vec<u8>, _mtime_ms: u64, done: Commit) {
        *self.committed.lock().unwrap() = Some(partial);
        done.finish(Ok(()));
    }
    fn abort(&mut self, _partial: Vec<u8>, _keep: bool) {}
    fn discard(&mut self, _key: &[u8; 16], _whole_group: bool) {}
}

fn local(id: &str, name: &str, udp_port: u16) -> LocalInfo {
    LocalInfo {
        device_id: id.into(),
        device_name: name.into(),
        udp_port,
        features: 0,
    }
}

/// First pairing with SAS, then a pinned reconnect that skips it, then encrypted input and an image
/// transfer over the resulting session, then an unpinned attacker.
///
/// Breaking any of these fails it: the shared handshake order and the SAS agreement between the two
/// real roles, certificate pinning on reconnect, key agreement through the TLS exporter (the UDP
/// stream only decrypts if both sides derived the same key), the AEAD and replay window on the wire,
/// the transfer protocol and its hash check, and image sanitization of what arrives. The forged
/// datagram carries a fresh sequence number, so only the AEAD tag check can refuse it.
#[tokio::test]
async fn e2e_pairing_pinned_reconnect_input_stream_and_image_transfer() {
    let win_id = DeviceIdentity::generate("win-host-e2e").unwrap();
    let phone_id = DeviceIdentity::generate("pixel-10-e2e").unwrap();
    let attacker_id = DeviceIdentity::generate("lan-mitm-attacker").unwrap();

    // --- Stage 1: first contact, both sides in pairing mode, SAS confirmed on both screens ---
    let mut first = connect_pair(&phone_id, &win_id, false, false).await;
    let (phone_prompt, win_prompt) = (ScriptedPrompt::new(true), ScriptedPrompt::new(true));
    let (phone_info, win_info) = (
        local("pixel-10-e2e", "Pixel", 0),
        local("win-host-e2e", "STUDIO-PC", 41722),
    );
    let (phone_out, win_out) = tokio::join!(
        handshake(
            &mut first.phone,
            Role::Phone,
            &phone_info,
            false,
            phone_id.fingerprint_sha256,
            &*phone_prompt
        ),
        handshake(
            &mut first.host,
            Role::Host,
            &win_info,
            false,
            win_id.fingerprint_sha256,
            &*win_prompt
        ),
    );
    let (phone_out, win_out) = (phone_out.unwrap(), win_out.unwrap());
    assert!(phone_out.paired_now && win_out.paired_now);
    assert_eq!(
        phone_prompt.codes(),
        win_prompt.codes(),
        "both devices must show the same SAS"
    );
    assert_eq!(phone_prompt.codes().len(), 1);
    assert_eq!(win_out.peer_fp, phone_id.fingerprint_sha256);
    assert_eq!(phone_out.peer_fp, win_id.fingerprint_sha256);
    drop(first);

    // --- Stage 2: both sides now pin each other; reconnect runs no SAS ---
    let pair = connect_pair(&phone_id, &win_id, true, true).await;
    let (mut phone_stream, mut win_stream) = (pair.phone, pair.host);
    let udp_rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    udp_rx
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let win_info = local(
        "win-host-e2e",
        "STUDIO-PC",
        udp_rx.local_addr().unwrap().port(),
    );
    let (phone_out, win_out) = tokio::join!(
        handshake(
            &mut phone_stream,
            Role::Phone,
            &phone_info,
            true,
            phone_id.fingerprint_sha256,
            &*phone_prompt
        ),
        handshake(
            &mut win_stream,
            Role::Host,
            &win_info,
            true,
            win_id.fingerprint_sha256,
            &*win_prompt
        ),
    );
    let (phone_out, win_out) = (phone_out.unwrap(), win_out.unwrap());
    assert!(
        !phone_out.paired_now && !win_out.paired_now,
        "pinned reconnect must not run SAS"
    );
    assert_eq!(phone_prompt.codes().len(), 1, "no second prompt");
    assert_eq!(phone_out.udp_key, win_out.udp_key);

    // Encrypted UDP input under the exporter-derived key; a replay and a forgery are refused, each
    // for its own reason.
    let udp_key = win_out.udp_key;
    let udp_target = format!("127.0.0.1:{}", phone_out.peer_udp_port)
        .parse()
        .unwrap();
    let udp_tx = UdpInputSender::connect(udp_target, &phone_out.udp_key).unwrap();
    for (dx, dy) in [(5, -3), (6, -4), (4, -2), (1, 1)] {
        udp_tx
            .send(&InputState {
                dx,
                dy,
                ..InputState::default()
            })
            .unwrap();
    }
    let host_udp = tokio::task::spawn_blocking(move || {
        let mut opener = UdpOpener::new(&udp_key);
        let (mut total_dx, mut total_dy) = (0i32, 0i32);
        let mut buf = [0u8; 64];
        let mut last_wire = [0u8; 64];
        for _ in 0..3 {
            let (len, _from) = udp_rx.recv_raw(&mut buf).unwrap();
            let (_seq, pkt) = opener.open(&buf[..len]).unwrap();
            total_dx += i32::from(pkt.dx);
            total_dy += i32::from(pkt.dy);
            last_wire[..len].copy_from_slice(&buf[..len]);
        }
        assert_eq!((total_dx, total_dy), (15, -9));
        assert_eq!(
            opener.open(&last_wire[..38]).unwrap_err(),
            UdpReject::Replay,
            "replayed datagram must be refused"
        );

        // Sequence 4 has never been opened, so the replay window lets it through to the tag check.
        let (len, _from) = udp_rx.recv_raw(&mut buf).unwrap();
        let mut forged = buf;
        forged[20] ^= 0x01;
        assert_eq!(
            opener.open(&forged[..len]).unwrap_err(),
            UdpReject::Auth,
            "forged datagram must fail the tag check"
        );
        let (seq, pkt) = opener.open(&buf[..len]).unwrap();
        assert_eq!(
            (seq, pkt.dx, pkt.dy),
            (4, 1, 1),
            "the forgery did not use up seq 4"
        );
    });

    // Session over the pinned connection: sensitive clipboard text, then an image as a transfer.
    let (pr, pw) = phone_stream.into_split();
    let (wr, ww) = win_stream.into_split();
    let phone = Session::start(pr, pw);
    let mut win = Session::start(wr, ww);
    let mut phone_incoming = phone.incoming;

    phone
        .hi
        .send(ControlFrame::ClipboardText(ClipboardTextFrame {
            text: "482910".into(),
            sensitive: true,
        }))
        .await
        .unwrap();

    let mut img = RgbaImage::new(4, 3);
    img.put_pixel(1, 1, Rgba([12, 200, 90, 255]));
    let mut raw_png = Vec::new();
    img.write_to(&mut Cursor::new(&mut raw_png), ImageFormat::Png)
        .unwrap();
    let phone_sender = TransferSender::start(phone.bulk.clone(), Arc::new(|_| {}));
    assert!(phone_sender.send(OutgoingFile::file(
        1,
        TransferKind::ClipboardImage,
        [1; 16],
        "clip.png",
        Arc::new(raw_png),
    )));
    // The phone's sender streams once the host's answer reaches it.
    let answers = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(frame) = phone_incoming.recv().await {
            let done = matches!(frame, ControlFrame::TransferResult { .. });
            seen.push(frame.clone());
            phone_sender.handle(frame);
            if done {
                break;
            }
        }
        seen
    });

    let sink = ImageSink::default();
    let limits = Limits {
        max_image_bytes: MAX_CLIPBOARD_IMAGE_BYTES as u64,
    };
    let win_hi = win.hi.clone();
    let replies = Arc::new(move |frame| win_hi.try_send(frame).unwrap());
    let mut receiver = TransferReceiver::new(sink.clone(), limits, replies, Arc::new(|_| {}));
    let mut got_text = false;
    while sink.committed.lock().unwrap().is_none() {
        match win.incoming.recv().await.expect("session ended early") {
            ControlFrame::ClipboardText(clip) => {
                assert_eq!(clip.text, "482910");
                assert!(clip.sensitive);
                got_text = true;
            }
            other if for_receiver(&other) => receiver.handle(&other),
            other => panic!("unexpected {}", other.kind_name()),
        }
    }
    assert!(
        got_text,
        "the clipboard text arrives on the same session as the image transfer"
    );
    let image = sink.committed.lock().unwrap().take().unwrap();
    let sanitized = sanitize_clipboard_image(&image, 1024 * 1024).unwrap();
    assert_eq!((sanitized.width, sanitized.height), (4, 3));
    assert_eq!(
        detect_image_magic(&sanitized.png_bytes),
        Some(DetectedImageFormat::Png)
    );
    let answers = answers.await.unwrap();
    assert!(matches!(
        answers[..],
        [
            ControlFrame::TransferAccept {
                transfer_id: 1,
                resume_pieces: 0,
                ..
            },
            ControlFrame::TransferResult {
                transfer_id: 1,
                ok: true,
                ..
            }
        ]
    ));
    host_udp.await.unwrap();

    // --- Stage 3: an unpinned attacker must never complete mTLS against a pinned host ---
    let strict_server = build_server_config(
        &win_id,
        PeerTrustMode::Pinned([phone_id.fingerprint_sha256].into()),
    )
    .unwrap();
    let attacker_client = build_client_config(
        &attacker_id,
        PeerTrustMode::Pinned([win_id.fingerprint_sha256].into()),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let reject_server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_mtls(tcp, strict_server).await.map(|_| ())
    });
    let _ = connect_mtls(addr, attacker_client).await;
    assert!(
        matches!(reject_server.await.unwrap(), Err(SynkError::PeerMismatch)),
        "the host must refuse an unpinned client certificate"
    );
}

/// Sanitizer boundary conditions: a PNG header over garbage, a payload over the byte cap, and hostile
/// file names (traversal, alternate data streams, reserved device names, NUL) are all refused.
#[test]
fn sanitizer_blocks_adversarial_mutations() {
    // 1) Valid PNG header followed by garbage body must be rejected during decode.
    let mut corrupt_png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    corrupt_png.extend_from_slice(&[0xDE; 32]);
    assert!(sanitize_clipboard_image(&corrupt_png, 1024 * 1024).is_err());

    // 2) Valid image exceeding byte cap must be rejected before decode.
    let mut img = RgbaImage::new(16, 16);
    img.put_pixel(0, 0, Rgba([255, 255, 255, 255]));
    let mut raw = Vec::new();
    img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png)
        .unwrap();
    assert!(sanitize_clipboard_image(&raw, raw.len() - 1).is_err());
    assert!(sanitize_clipboard_image(&raw, raw.len()).is_ok());

    // 3) NTFS traversal, ADS, null bytes and reserved names are made harmless, never kept.
    for (name, clean) in [
        (
            "..\\..\\Windows\\System32\\cmd.exe",
            vec!["Windows", "System32", "cmd.exe"],
        ),
        ("subdir/payload.png", vec!["subdir", "payload.png"]),
        (
            "photo.jpg:Zone.Identifier",
            vec!["photo.jpg_Zone.Identifier"],
        ),
        ("AUX.png", vec!["_AUX.png"]),
        ("LPT1", vec!["_LPT1"]),
        ("bad\0name.txt", vec!["bad_name.txt"]),
        ("   ...   ", vec![]),
    ] {
        assert_eq!(sanitize_relpath(name), clean, "{name:?}");
    }
}
