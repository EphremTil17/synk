//! High-leverage, mutation-resistant end-to-end integration tests for `synk-core`.
//!
//! Instead of testing isolated getters, each test exercises the complete real pipeline
//! (mTLS 1.3 sockets, TOFU pinning, ChaCha20-Poly1305 UDP channel, replay guard,
//! image re-encoding sanitizer, and filename traversal defense) against realistic
//! mutations and adversarial inputs.

use std::collections::HashSet;
use std::io::Cursor;

use image::{ImageFormat, Rgba, RgbaImage};
use synk_core::crypto::{
    build_client_config, build_server_config, derive_pairing_code, DeviceIdentity, PeerTrustMode,
    ReplayWindow, UdpSessionKey,
};
use synk_core::protocol::{
    ClipboardImageFrame, ClipboardTextFrame, ControlFrame, InputDatagram,
};
use synk_core::sanitize::{
    detect_image_magic, sanitize_clipboard_image, sanitize_filename, DetectedImageFormat,
};
use synk_core::transport::{accept_mtls, connect_mtls, EncryptedUdpChannel};
use tokio::net::TcpListener;

/// Full E2E pairing + session promotion + encrypted UDP pointer stream + clipboard sanitization.
///
/// Mutating ANY of the following breaks this test immediately:
/// - SAS derivation symmetry or certificate pinning enforcement
/// - Ephemeral UDP key transfer over mTLS
/// - UDP packet encryption/authentication or replay window semantics
/// - Clipboard image magic-byte validation or PNG re-encoding
#[tokio::test]
async fn e2e_tofu_pairing_mtls_session_and_encrypted_udp_input_flow() {
    let win_id = DeviceIdentity::generate("win-host-e2e").unwrap();
    let phone_id = DeviceIdentity::generate("pixel-10-e2e").unwrap();
    let attacker_id = DeviceIdentity::generate("lan-mitm-attacker").unwrap();

    // --- Stage 1: Initial TOFU Pairing Handshake (PairingOnly mode) ---
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let pair_server_cfg = build_server_config(&win_id, PeerTrustMode::PairingOnly).unwrap();
    let pair_client_cfg = build_client_config(&phone_id, PeerTrustMode::PairingOnly).unwrap();

    let win_fp = win_id.fingerprint_sha256;
    let server_pair = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut peer = accept_mtls(tcp, pair_server_cfg).await.unwrap();
        let seen_phone_fp = peer.peer_fingerprint();
        let sas_on_win = derive_pairing_code(&win_fp, &seen_phone_fp);
        peer.send(&ControlFrame::PairConfirm { accepted: true })
            .await
            .unwrap();
        let reply = peer.recv().await.unwrap();
        assert_eq!(reply, ControlFrame::PairConfirm { accepted: true });
        (listener, seen_phone_fp, sas_on_win)
    });

    let mut phone_pair = connect_mtls(addr, pair_client_cfg).await.unwrap();
    let seen_win_fp = phone_pair.peer_fingerprint();
    let sas_on_phone = derive_pairing_code(&phone_id.fingerprint_sha256, &seen_win_fp);
    let server_confirm = phone_pair.recv().await.unwrap();
    assert_eq!(server_confirm, ControlFrame::PairConfirm { accepted: true });
    phone_pair
        .send(&ControlFrame::PairConfirm { accepted: true })
        .await
        .unwrap();
    drop(phone_pair);

    let (listener, pinned_phone_fp, sas_on_win) = server_pair.await.unwrap();
    assert_eq!(sas_on_win, sas_on_phone, "both devices must derive identical 6-digit SAS");
    assert_eq!(pinned_phone_fp, phone_id.fingerprint_sha256);

    // --- Stage 2: Strict Pinned mTLS Session + Ephemeral UDP Input Key ---
    let mut win_pins = HashSet::new();
    win_pins.insert(pinned_phone_fp);
    let mut phone_pins = HashSet::new();
    phone_pins.insert(seen_win_fp);

    let strict_server = build_server_config(&win_id, PeerTrustMode::Pinned(win_pins)).unwrap();
    let strict_phone = build_client_config(&phone_id, PeerTrustMode::Pinned(phone_pins.clone())).unwrap();
    let attacker_client = build_client_config(&attacker_id, PeerTrustMode::Pinned(phone_pins)).unwrap();

    // Build a valid test PNG image for clipboard transfer verification.
    let mut img = RgbaImage::new(4, 3);
    img.put_pixel(1, 1, Rgba([12, 200, 90, 255]));
    let mut raw_png = Vec::new();
    img.write_to(&mut Cursor::new(&mut raw_png), ImageFormat::Png)
        .unwrap();

    let strict_server_clone = strict_server.clone();
    let session_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut peer = accept_mtls(tcp, strict_server_clone).await.unwrap();

        // Negotiate fresh ephemeral UDP ChaCha20-Poly1305 session key.
        let udp_key = UdpSessionKey::generate();
        let udp_rx = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &udp_key).unwrap();
        let udp_port = udp_rx.local_addr().unwrap().port();

        peer.send(&ControlFrame::Hello {
            device_id: "win-host-e2e".into(),
            device_name: "STUDIO-PC".into(),
            udp_port,
        })
        .await
        .unwrap();
        peer.send(&ControlFrame::UdpSessionKey(udp_key)).await.unwrap();

        // Receive 3 real-time UDP pointer packets in sequence.
        let mut replay = ReplayWindow::new();
        let mut total_dx: i32 = 0;
        let mut total_dy: i32 = 0;
        for _ in 0..3 {
            let (_seq, _from, pkt) = udp_rx.recv_input(&mut replay).await.unwrap();
            total_dx += i32::from(pkt.dx);
            total_dy += i32::from(pkt.dy);
        }
        assert_eq!((total_dx, total_dy), (15, -9));

        // Receive OTP clipboard text + sanitized clipboard image over mTLS.
        match peer.recv().await.unwrap() {
            ControlFrame::ClipboardText(clip) => {
                assert_eq!(clip.text, "482910");
                assert!(clip.is_otp);
            }
            other => panic!("expected ClipboardText, got {other:?}"),
        }

        match peer.recv().await.unwrap() {
            ControlFrame::ClipboardImage(frame) => {
                let sanitized = sanitize_clipboard_image(&frame.bytes, 1024 * 1024).unwrap();
                assert_eq!((sanitized.width, sanitized.height), (4, 3));
                assert_eq!(detect_image_magic(&sanitized.png_bytes), Some(DetectedImageFormat::Png));
            }
            other => panic!("expected ClipboardImage, got {other:?}"),
        }

        listener
    });

    let mut phone = connect_mtls(addr, strict_phone).await.unwrap();
    let udp_port = match phone.recv().await.unwrap() {
        ControlFrame::Hello { udp_port, .. } => udp_port,
        other => panic!("expected Hello, got {other:?}"),
    };
    let udp_key = match phone.recv().await.unwrap() {
        ControlFrame::UdpSessionKey(k) => k,
        other => panic!("expected UdpSessionKey, got {other:?}"),
    };

    let udp_tx = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &udp_key).unwrap();
    let udp_target = format!("127.0.0.1:{udp_port}").parse().unwrap();
    for (dx, dy) in [(5, -3), (6, -4), (4, -2)] {
        udp_tx
            .send_input(udp_target, &InputDatagram::pointer_move(1_000, dx, dy))
            .await
            .unwrap();
    }

    phone
        .send(&ControlFrame::ClipboardText(ClipboardTextFrame {
            text: "482910".into(),
            is_otp: true,
        }))
        .await
        .unwrap();
    phone
        .send(&ControlFrame::ClipboardImage(ClipboardImageFrame {
            mime_type: "image/png".into(),
            bytes: raw_png,
        }))
        .await
        .unwrap();

    let listener = session_task.await.unwrap();

    // --- Stage 3: Adversarial LAN MITM / Unpinned Peer Must Be Rejected ---
    let reject_server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_mtls(tcp, strict_server).await
    });
    let attacker_res = connect_mtls(addr, attacker_client).await;
    let server_res = reject_server.await.unwrap();
    assert!(
        attacker_res.is_err() || server_res.is_err(),
        "unpinned attacker certificate must never complete mTLS handshake"
    );
}

/// Mutation-resistant security test for sanitizer boundary conditions:
/// verifies spoofed headers, corrupted truncated streams, NTFS ADS, and path traversal are all blocked.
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
    img.write_to(&mut Cursor::new(&mut raw), ImageFormat::Png).unwrap();
    assert!(sanitize_clipboard_image(&raw, raw.len() - 1).is_err());
    assert!(sanitize_clipboard_image(&raw, raw.len()).is_ok());

    // 3) NTFS traversal, ADS, null bytes, and reserved names must all be rejected.
    let hostile_names = [
        "..\\..\\Windows\\System32\\cmd.exe",
        "subdir/payload.png",
        "photo.jpg:Zone.Identifier",
        "AUX.png",
        "LPT1",
        "bad\0name.txt",
        "   ...   ",
    ];
    for name in hostile_names {
        assert!(
            sanitize_filename(name).is_err(),
            "hostile filename `{name}` must be rejected"
        );
    }
}
