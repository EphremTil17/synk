use std::net::SocketAddr;
use std::sync::Arc;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ServerConfig};
use tokio::net::TcpStream;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};

use crate::crypto::identity::sha256_bytes;
use crate::error::{SynkError, SynkResult};
use crate::protocol::{read_frame, write_frame, ControlFrame};

/// Authenticated mutual-TLS 1.3 control stream with `TCP_NODELAY` enabled.
pub struct MtlsPeerStream {
    stream: TlsStream<TcpStream>,
    peer_fingerprint: [u8; 32],
}

impl MtlsPeerStream {
    pub fn peer_fingerprint(&self) -> [u8; 32] {
        self.peer_fingerprint
    }

    pub async fn send(&mut self, frame: &ControlFrame) -> SynkResult<()> {
        write_frame(&mut self.stream, frame).await
    }

    pub async fn recv(&mut self) -> SynkResult<ControlFrame> {
        read_frame(&mut self.stream).await
    }
}

/// Accept an incoming TCP connection and complete the mutual TLS 1.3 handshake.
pub async fn accept_mtls(
    tcp: TcpStream,
    server_config: Arc<ServerConfig>,
) -> SynkResult<MtlsPeerStream> {
    tcp.set_nodelay(true)?;
    let acceptor = TlsAcceptor::from(server_config);
    let tls = acceptor
        .accept(tcp)
        .await
        .map_err(|err| SynkError::Transport(format!("mTLS server handshake failed: {err}")))?;

    let peer_fp = extract_peer_fingerprint(tls.get_ref().1)?;
    Ok(MtlsPeerStream {
        stream: TlsStream::Server(tls),
        peer_fingerprint: peer_fp,
    })
}

/// Dial a remote Synk host over TCP and complete the mutual TLS 1.3 handshake.
pub async fn connect_mtls(
    addr: SocketAddr,
    client_config: Arc<ClientConfig>,
) -> SynkResult<MtlsPeerStream> {
    let tcp = TcpStream::connect(addr).await?;
    tcp.set_nodelay(true)?;

    let connector = TlsConnector::from(client_config);
    let server_name = ServerName::try_from("synk.local")
        .map_err(|err| SynkError::Transport(format!("invalid SNI: {err}")))?;

    let tls = connector
        .connect(server_name, tcp)
        .await
        .map_err(|err| SynkError::Transport(format!("mTLS client handshake failed: {err}")))?;

    let peer_fp = extract_peer_fingerprint(tls.get_ref().1)?;
    Ok(MtlsPeerStream {
        stream: TlsStream::Client(tls),
        peer_fingerprint: peer_fp,
    })
}

fn extract_peer_fingerprint(conn: &rustls::CommonState) -> SynkResult<[u8; 32]> {
    let certs = conn
        .peer_certificates()
        .ok_or_else(|| SynkError::UntrustedPeer("peer presented no TLS certificate".to_string()))?;
    let leaf = certs
        .first()
        .ok_or_else(|| SynkError::UntrustedPeer("peer certificate chain is empty".to_string()))?;
    Ok(sha256_bytes(leaf.as_ref()))
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use tokio::net::TcpListener;

    use crate::crypto::{build_client_config, build_server_config, DeviceIdentity, PeerTrustMode};

    use super::*;

    #[tokio::test]
    async fn mtls_pinned_handshake_accepts_trusted_and_rejects_untrusted() {
        let host_id = DeviceIdentity::generate("win-host").unwrap();
        let phone_id = DeviceIdentity::generate("pixel-10").unwrap();
        let rogue_id = DeviceIdentity::generate("rogue-phone").unwrap();

        let mut host_trusted = HashSet::new();
        host_trusted.insert(phone_id.fingerprint_sha256);

        let mut phone_trusted = HashSet::new();
        phone_trusted.insert(host_id.fingerprint_sha256);

        let server_cfg =
            build_server_config(&host_id, PeerTrustMode::Pinned(host_trusted)).unwrap();
        let phone_cfg =
            build_client_config(&phone_id, PeerTrustMode::Pinned(phone_trusted.clone())).unwrap();
        let rogue_cfg =
            build_client_config(&rogue_id, PeerTrustMode::Pinned(phone_trusted)).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 1) Trusted peer succeeds and exchanges frames.
        let srv_cfg_1 = Arc::clone(&server_cfg);
        let server_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut peer = accept_mtls(tcp, srv_cfg_1).await.unwrap();
            let msg = peer.recv().await.unwrap();
            peer.send(&msg).await.unwrap();
            (listener, peer.peer_fingerprint())
        });

        let mut client = connect_mtls(addr, phone_cfg).await.unwrap();
        let ping = ControlFrame::Ping { timestamp_us: 777 };
        client.send(&ping).await.unwrap();
        let reply = client.recv().await.unwrap();
        assert_eq!(reply, ping);

        let (listener, seen_fp) = server_task.await.unwrap();
        assert_eq!(seen_fp, phone_id.fingerprint_sha256);

        // 2) Untrusted rogue certificate must be rejected.
        let srv_cfg_2 = Arc::clone(&server_cfg);
        let reject_task = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            accept_mtls(tcp, srv_cfg_2).await
        });

        let rogue_res = connect_mtls(addr, rogue_cfg).await;
        let server_res = reject_task.await.unwrap();
        assert!(rogue_res.is_err() || server_res.is_err());
    }
}
