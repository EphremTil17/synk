use super::*;

#[test]
fn rtt_min_is_the_smallest_of_the_last_eight_samples() {
    let mut window = RttWindow::default();
    assert_eq!(window.push(500), 500);
    assert_eq!(window.push(900), 500);
    assert_eq!(window.push(100), 100);
    for _ in 0..7 {
        assert_eq!(window.push(800), 100);
    }
    // The 100 was the 3rd sample; after 8 newer ones it has left the window.
    assert_eq!(window.push(700), 700);
    assert_eq!(
        RttWindow::default().push(42),
        42,
        "a new session starts empty"
    );
}

#[tokio::test]
async fn host_notices_send_one_frame_per_change() {
    let (hi, mut rx) = mpsc::channel(4);
    let notifier = HostNotifier::new(hi);
    assert!(
        !notifier.notify(0, false),
        "the phone already assumes 0/false"
    );
    assert!(notifier.notify(1, false));
    assert!(!notifier.notify(1, false));
    assert!(notifier.notify(1, true));
    assert!(notifier.notify(0, true));
    assert!(!notifier.notify(0, true));
    let mut got = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        got.push(frame);
    }
    assert_eq!(
        got,
        [
            ControlFrame::HostNotice {
                input_block: 1,
                helper_on: false
            },
            ControlFrame::HostNotice {
                input_block: 1,
                helper_on: true
            },
            ControlFrame::HostNotice {
                input_block: 0,
                helper_on: true
            },
        ]
    );
}

#[tokio::test]
async fn a_full_lane_leaves_the_notice_for_the_next_call() {
    let (hi, mut rx) = mpsc::channel(1);
    hi.try_send(ControlFrame::Ping { timestamp_us: 1 }).unwrap();
    let notifier = HostNotifier::new(hi);
    assert!(!notifier.notify(2, false), "the lane is full");
    rx.try_recv().unwrap();
    assert!(notifier.notify(2, false), "retried, not deduplicated");
    assert_eq!(
        rx.try_recv().unwrap(),
        ControlFrame::HostNotice {
            input_block: 2,
            helper_on: false
        }
    );
}

mod versions {
    use std::collections::HashSet;
    use std::future::Future;
    use std::pin::Pin;
    use std::time::Duration;

    use tokio::net::TcpListener;
    use tokio::time::timeout;

    use crate::crypto::{build_client_config, build_server_config, DeviceIdentity, PeerTrustMode};
    use crate::error::SynkError;
    use crate::protocol::PROTOCOL_MAGIC;
    use crate::session::{handshake, LocalInfo, PairingPrompt, Role};
    use crate::transport::{accept_mtls, connect_mtls, MtlsPeerStream};

    /// A 0.4.0 phone's first frame, recorded from the v3 encoder before protocol 4:
    /// `Hello{device_id: "phone-1", device_name: "Pixel", udp_port: 41722, knows_peer: false}`.
    const V3_HELLO: [u8; 27] = [
        0x53, 0x59, 0x03, 0x01, 0x00, 0x00, 0x00, 0x13, 0x00, 0x07, b'p', b'h', b'o', b'n', b'e',
        b'-', b'1', 0x00, 0x05, b'P', b'i', b'x', b'e', b'l', 0xA2, 0xFA, 0x00,
    ];

    struct Never;

    impl PairingPrompt for Never {
        fn confirm(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
            Box::pin(async { false })
        }
    }

    fn local(udp_port: u16) -> LocalInfo {
        LocalInfo {
            device_id: "dev".into(),
            device_name: "Dev".into(),
            udp_port,
            features: 0,
        }
    }

    /// A trusted TLS pair on loopback: (phone, host).
    async fn pair() -> (MtlsPeerStream, MtlsPeerStream, [u8; 32], [u8; 32]) {
        let host = DeviceIdentity::generate("host").unwrap();
        let phone = DeviceIdentity::generate("phone").unwrap();
        let pinned = |fp| PeerTrustMode::Pinned(HashSet::from([fp]));
        let server = build_server_config(&host, pinned(phone.fingerprint_sha256)).unwrap();
        let client = build_client_config(&phone, pinned(host.fingerprint_sha256)).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = async { accept_mtls(listener.accept().await.unwrap().0, server).await };
        let (h, p) = tokio::join!(accept, connect_mtls(addr, client));
        (
            p.unwrap(),
            h.unwrap(),
            phone.fingerprint_sha256,
            host.fingerprint_sha256,
        )
    }

    /// What a 0.4.0 decoder makes of a header: the v3 check of magic and version byte.
    fn v3_header_check(header: &[u8]) -> Result<(), SynkError> {
        assert_eq!(header[0..2], PROTOCOL_MAGIC);
        if header[2] == 3 {
            Ok(())
        } else {
            Err(SynkError::ProtocolVersion(header[2]))
        }
    }

    #[tokio::test]
    async fn a_v3_phone_that_speaks_first_and_this_host_each_name_the_other_version() {
        let (mut phone, mut host, _, host_fp) = pair().await;
        let old_phone = async {
            phone.send_raw(&V3_HELLO).await.unwrap();
            let answer = phone.recv_raw(8).await.unwrap();
            v3_header_check(&answer)
        };
        let info = local(41722);
        let (phone_err, host_res) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                old_phone,
                handshake(&mut host, Role::Host, &info, true, host_fp, &Never)
            )
        })
        .await
        .expect("v3 version exchange must complete promptly");
        assert!(matches!(
            host_res.unwrap_err(),
            SynkError::ProtocolVersion(3)
        ));
        assert!(matches!(phone_err, Err(SynkError::ProtocolVersion(4))));
    }

    #[tokio::test]
    async fn this_phone_names_a_newer_hosts_version_when_it_answers() {
        let (mut phone, mut host, phone_fp, _) = pair().await;
        // A future v5 host answers with its own version header before closing.
        let v5_answer = [0x53, 0x59, 0x05, 0x01, 0x00, 0x00, 0x00, 0x00];
        let newer_host = async {
            let _ = host.recv_raw(8).await.unwrap();
            host.send_raw(&v5_answer).await.unwrap();
            host
        };
        let info = local(0);
        let (phone_res, _host) = tokio::join!(
            handshake(&mut phone, Role::Phone, &info, true, phone_fp, &Never),
            newer_host
        );
        let err = phone_res.unwrap_err();
        assert!(matches!(err, SynkError::ProtocolVersion(5)), "{err:?}");
        assert!(err.to_string().contains("update Synk on this device"));
    }

    #[tokio::test]
    async fn a_v3_host_that_closes_without_answering_ends_with_peer_closed() {
        let (mut phone, mut host, phone_fp, _) = pair().await;
        // A real 0.4.0 PC reads the v4 header, rejects the version, and closes without answering.
        let old_host = async {
            let _ = host.recv_raw(8).await.unwrap();
            drop(host);
        };
        let info = local(0);
        let (phone_res, ()) = tokio::join!(
            handshake(&mut phone, Role::Phone, &info, true, phone_fp, &Never),
            old_host
        );
        let err = phone_res.unwrap_err();
        assert!(matches!(err, SynkError::PeerClosed), "{err:?}");
    }
}
