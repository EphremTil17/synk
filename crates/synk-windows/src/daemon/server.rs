use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use synk_core::crypto::{
    build_server_config, derive_pairing_code, PeerTrustMode, ReplayWindow, UdpSessionKey,
};
use synk_core::discovery::{DiscoveryBeacon, DiscoverySocket};
use synk_core::protocol::{
    ClipboardImageFrame, ClipboardTextFrame, ControlFrame, FileCompleteFrame,
};
use synk_core::transport::{accept_mtls, EncryptedUdpChannel, MtlsPeerStream};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};

use crate::clipboard::monitor::spawn_clipboard_listener;
use crate::clipboard::LocalClipboardItem;
use crate::daemon::{ConnectedPeerView, DaemonState, PendingPairingSlot, PendingPairingView};
use crate::files::FileTransferManager;
use crate::input::WindowsInputInjector;

/// Spawn all background daemon loops (LAN discovery + mTLS TCP control + clipboard watcher).
pub fn spawn_daemon_loops(state: Arc<DaemonState>) {
    let discovery_state = Arc::clone(&state);
    tokio::spawn(async move {
        run_discovery_broadcaster(discovery_state).await;
    });

    let tcp_state = Arc::clone(&state);
    tokio::spawn(async move {
        if let Err(err) = run_control_server(tcp_state).await {
            error!(error = %err, "TCP control server exited unexpectedly");
        }
    });
}

async fn run_discovery_broadcaster(state: Arc<DaemonState>) {
    let port = state.config.read().unwrap().network.discovery_port;
    let socket = match DiscoverySocket::bind(port) {
        Ok(s) => s,
        Err(err) => {
            warn!(port, error = %err, "could not bind LAN discovery UDP port");
            return;
        }
    };

    info!(port, "LAN discovery beacon broadcaster running");

    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        ticker.tick().await;
        let cfg = state.config.read().unwrap().clone();
        let beacon = DiscoveryBeacon {
            device_id: cfg.device.id,
            device_name: cfg.device.name,
            control_port: cfg.network.control_port,
        };
        if let Err(err) = socket.broadcast(&beacon).await {
            debug!(error = %err, "LAN beacon broadcast skipped");
        }
    }
}

async fn run_control_server(state: Arc<DaemonState>) -> synk_core::SynkResult<()> {
    let control_port = state.config.read().unwrap().network.control_port;
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), control_port);
    let listener = TcpListener::bind(bind_addr).await?;
    info!(%bind_addr, "mTLS 1.3 control server listening");

    // Single process-wide Windows clipboard watcher forwarding updates to whichever peer is active.
    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<ControlFrame>();
    let clip_state = Arc::clone(&state);
    let mut win_clip_events = spawn_clipboard_listener();
    let active_outbound: Arc<tokio::sync::RwLock<Option<mpsc::UnboundedSender<ControlFrame>>>> =
        Arc::new(tokio::sync::RwLock::new(None));

    let forward_outbound = Arc::clone(&active_outbound);
    tokio::spawn(async move {
        while win_clip_events.recv().await.is_some() {
            let cfg = clip_state.config.read().unwrap().clone();
            if !cfg.clipboard.send_enabled {
                continue;
            }
            let max_img_bytes = (cfg.clipboard.max_image_mb as usize) * 1024 * 1024;
            if let Some(item) = clip_state
                .clipboard
                .read_local_if_new(cfg.clipboard.allow_images, max_img_bytes)
            {
                let frame = match item {
                    LocalClipboardItem::Text(text) => ControlFrame::ClipboardText(
                        ClipboardTextFrame {
                            text,
                            is_otp: false,
                        },
                    ),
                    LocalClipboardItem::ImagePng(bytes) => {
                        ControlFrame::ClipboardImage(ClipboardImageFrame {
                            mime_type: "image/png".to_string(),
                            bytes,
                        })
                    }
                };
                let _ = clip_tx.send(frame);
            }
        }
    });

    tokio::spawn(async move {
        while let Some(frame) = clip_rx.recv().await {
            if let Some(tx) = forward_outbound.read().await.as_ref() {
                let _ = tx.send(frame);
            }
        }
    });

    loop {
        let (tcp, remote_addr) = listener.accept().await?;
        let pairing_open = *state.pairing_mode.read().unwrap();
        let trust_mode = if pairing_open {
            PeerTrustMode::PairingOnly
        } else {
            let pinned = state.trust_store.read().unwrap().fingerprint_set();
            PeerTrustMode::Pinned(pinned)
        };

        let server_cfg = match build_server_config(&state.identity, trust_mode) {
            Ok(cfg) => cfg,
            Err(err) => {
                error!(error = %err, "failed to build TLS server config");
                continue;
            }
        };

        let session_state = Arc::clone(&state);
        let session_outbound = Arc::clone(&active_outbound);
        tokio::spawn(async move {
            match accept_mtls(tcp, server_cfg).await {
                Ok(peer_stream) => {
                    if let Err(err) = handle_peer_session(
                        session_state,
                        peer_stream,
                        remote_addr,
                        session_outbound,
                    )
                    .await
                    {
                        warn!(%remote_addr, error = %err, "peer session ended");
                    }
                }
                Err(err) => {
                    warn!(%remote_addr, error = %err, "rejected untrusted or invalid mTLS peer");
                }
            }
        });
    }
}

async fn handle_peer_session(
    state: Arc<DaemonState>,
    mut peer: MtlsPeerStream,
    remote_addr: SocketAddr,
    active_outbound: Arc<tokio::sync::RwLock<Option<mpsc::UnboundedSender<ControlFrame>>>>,
) -> synk_core::SynkResult<()> {
    let peer_fp = peer.peer_fingerprint();
    let already_trusted = state
        .trust_store
        .read()
        .unwrap()
        .fingerprint_set()
        .contains(&peer_fp);

    // First frame MUST be `Hello`.
    let (peer_id, peer_name) = match peer.recv().await? {
        ControlFrame::Hello {
            device_id,
            device_name,
            ..
        } => (device_id, device_name),
        other => {
            return Err(synk_core::SynkError::Protocol(format!(
                "expected Hello frame first, got {other:?}"
            )))
        }
    };

    // Send our own Hello with our configured UDP input port.
    let cfg_now = state.config.read().unwrap().clone();
    peer.send(&ControlFrame::Hello {
        device_id: cfg_now.device.id,
        device_name: cfg_now.device.name,
        udp_port: cfg_now.network.input_udp_port,
    })
    .await?;

    // If this peer is not yet pinned, run the 6-digit SAS pairing confirmation flow.
    if !already_trusted {
        let approved = run_sas_pairing(&state, &peer_id, &peer_name, peer_fp).await?;
        peer.send(&ControlFrame::PairConfirm { accepted: approved })
            .await?;
        if !approved {
            return Err(synk_core::SynkError::UntrustedPeer(
                "user rejected pairing request".to_string(),
            ));
        }

        // Wait for peer's confirmation too.
        match peer.recv().await? {
            ControlFrame::PairConfirm { accepted: true } => {
                state
                    .trust_store
                    .write()
                    .unwrap()
                    .pin_peer(peer_id.clone(), peer_name.clone(), peer_fp)?;
                *state.pairing_mode.write().unwrap() = false;
                state.push_activity("pair", format!("Paired with {peer_name}"));
            }
            _ => {
                return Err(synk_core::SynkError::UntrustedPeer(
                    "peer cancelled pairing".to_string(),
                ))
            }
        }
    }

    // Negotiate a fresh ephemeral ChaCha20-Poly1305 session key for low-latency UDP input.
    let udp_key = UdpSessionKey::generate();
    let udp_port = state.config.read().unwrap().network.input_udp_port;
    let udp_bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), udp_port);
    let udp_channel = EncryptedUdpChannel::bind(udp_bind, &udp_key)?;
    peer.send(&ControlFrame::UdpSessionKey(udp_key)).await?;

    info!(device = %peer_name, %remote_addr, udp_port, "paired session established");
    *state.connected_peer.write().unwrap() = Some(ConnectedPeerView {
        device_id: peer_id.clone(),
        device_name: peer_name.clone(),
        ip: remote_addr.ip().to_string(),
        udp_packets_received: 0,
        last_rtt_us: 0,
    });
    state.push_activity("connect", format!("Connected to {peer_name}"));

    // Spawn dedicated zero-allocation UDP input loop for this session.
    let udp_state = Arc::clone(&state);
    let udp_task = tokio::spawn(async move {
        run_udp_input_loop(udp_state, udp_channel).await;
    });

    // Register outbound channel so local Windows clipboard updates push to this phone.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<ControlFrame>();
    *active_outbound.write().await = Some(out_tx);

    let injector = WindowsInputInjector::new();
    let mut file_mgr = FileTransferManager::new(state.downloads_dir.clone());

    let session_result = loop {
        tokio::select! {
            maybe_out = out_rx.recv() => {
                let Some(frame) = maybe_out else { break Ok(()); };
                if let Err(err) = peer.send(&frame).await {
                    break Err(err);
                }
            }
            incoming = peer.recv() => {
                let frame = match incoming {
                    Ok(f) => f,
                    Err(err) => break Err(err),
                };
                handle_control_frame(&state, &mut peer, &injector, &mut file_mgr, frame).await?;
            }
        }
    };

    udp_task.abort();
    *active_outbound.write().await = None;
    *state.connected_peer.write().unwrap() = None;
    state.push_activity("disconnect", format!("Disconnected from {peer_name}"));
    session_result
}

async fn run_sas_pairing(
    state: &Arc<DaemonState>,
    device_id: &str,
    device_name: &str,
    peer_fp: [u8; 32],
) -> synk_core::SynkResult<bool> {
    let sas_code = derive_pairing_code(&state.identity.fingerprint_sha256, &peer_fp);
    let fp_hex = hex::encode(peer_fp);
    let (tx, rx) = oneshot::channel();

    {
        let mut slot = state.pending_pairing.lock().await;
        *slot = Some(PendingPairingSlot {
            view: PendingPairingView {
                device_id: device_id.to_string(),
                device_name: device_name.to_string(),
                sas_code: sas_code.clone(),
                fingerprint_short: fp_hex[..12].to_string(),
            },
            responder: tx,
        });
    }

    info!(device = %device_name, %sas_code, "awaiting user confirmation for 6-digit SAS pairing");
    state.notify_ui();
    let approved = tokio::time::timeout(Duration::from_secs(60), rx)
        .await
        .ok()
        .and_then(|res| res.ok())
        .unwrap_or(false);

    let mut slot = state.pending_pairing.lock().await;
    *slot = None;
    drop(slot);
    state.notify_ui();
    Ok(approved)
}

async fn run_udp_input_loop(state: Arc<DaemonState>, udp: EncryptedUdpChannel) {
    let mut replay = ReplayWindow::new();
    let mut injector = WindowsInputInjector::new();

    loop {
        match udp.recv_input(&mut replay).await {
            Ok((_seq, _from, pkt)) => {
                let (enabled, sensitivity) = {
                    let cfg = state.config.read().unwrap();
                    (cfg.input.remote_input_enabled, cfg.input.pointer_sensitivity)
                };
                if enabled {
                    injector.apply_datagram(&pkt, sensitivity);
                }
                if let Some(peer) = state.connected_peer.write().unwrap().as_mut() {
                    peer.udp_packets_received += 1;
                }
            }
            Err(err) => {
                debug!(error = %err, "ignored invalid/replayed UDP input packet");
            }
        }
    }
}

async fn handle_control_frame(
    state: &Arc<DaemonState>,
    peer: &mut MtlsPeerStream,
    injector: &WindowsInputInjector,
    file_mgr: &mut FileTransferManager,
    frame: ControlFrame,
) -> synk_core::SynkResult<()> {
    let cfg = state.config.read().unwrap().clone();

    match frame {
        ControlFrame::MouseButton(btn) => {
            if cfg.input.remote_input_enabled {
                injector.apply_button(&btn);
            }
        }
        ControlFrame::KeyEvent(ev) => {
            if cfg.input.remote_input_enabled {
                injector.apply_key(&ev);
            }
        }
        ControlFrame::ClipboardText(clip) => {
            if cfg.clipboard.receive_enabled {
                state.clipboard.write_remote_text(
                    &clip.text,
                    clip.is_otp,
                    cfg.clipboard.otp_auto_clear_secs,
                )?;
                let label = if clip.is_otp {
                    "OTP copied to clipboard (auto-clearing)"
                } else {
                    "Text copied to clipboard"
                };
                state.push_activity("clipboard", label);
            }
        }
        ControlFrame::ClipboardImage(img) => {
            if cfg.clipboard.receive_enabled && cfg.clipboard.allow_images {
                let max_bytes = (cfg.clipboard.max_image_mb as usize) * 1024 * 1024;
                state.clipboard.write_remote_image(&img.bytes, max_bytes)?;
                state.push_activity(
                    "image",
                    format!("Image copied to clipboard ({} KB)", img.bytes.len() / 1024),
                );
            }
        }
        ControlFrame::FileOffer(offer) => {
            file_mgr.handle_offer(&offer)?;
        }
        ControlFrame::FileChunk(chunk) => {
            file_mgr.handle_chunk(&chunk)?;
        }
        ControlFrame::FileComplete(done) => {
            let result = file_mgr.handle_complete(&done);
            let verified = result.is_ok();
            peer.send(&ControlFrame::FileComplete(FileCompleteFrame {
                transfer_id: done.transfer_id,
                verified,
            }))
            .await?;
            if let Ok(done_info) = result {
                state.push_activity(
                    "file",
                    format!(
                        "Saved {} ({} KB)",
                        done_info.file_name,
                        done_info.total_bytes / 1024
                    ),
                );
            }
        }
        ControlFrame::Ping { timestamp_us } => {
            peer.send(&ControlFrame::Pong { timestamp_us }).await?;
        }
        ControlFrame::Pong { .. }
        | ControlFrame::Hello { .. }
        | ControlFrame::PairConfirm { .. }
        | ControlFrame::UdpSessionKey(_) => {}
    }

    Ok(())
}
