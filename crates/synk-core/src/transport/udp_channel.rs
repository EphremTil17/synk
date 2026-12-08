use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::crypto::{ReplayWindow, UdpCipher, UdpSessionKey};
use crate::error::SynkResult;
use crate::protocol::{InputDatagram, INPUT_DATAGRAM_PLAIN_LEN, INPUT_DATAGRAM_WIRE_LEN};

/// Differentiated Services Code Point (DSCP EF / Low Delay = 0xB8) for Wi-Fi WMM Voice/Interactive priority.
const IP_TOS_LOW_DELAY: u32 = 0xB8;

/// Zero-allocation encrypted UDP channel optimized for high-polling-rate pointer input.
pub struct EncryptedUdpChannel {
    socket: UdpSocket,
    cipher: UdpCipher,
    next_seq: AtomicU64,
}

impl EncryptedUdpChannel {
    /// Bind an encrypted UDP channel on `bind_addr` with low-delay socket QoS enabled.
    pub fn bind(bind_addr: SocketAddr, session_key: &UdpSessionKey) -> SynkResult<Self> {
        let domain = match bind_addr {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        };
        let raw = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        raw.set_nonblocking(true)?;

        // Request low-latency Wi-Fi QoS priority (best-effort; ignore if OS restricts DSCP).
        if matches!(bind_addr, SocketAddr::V4(_)) {
            let _ = raw.set_tos(IP_TOS_LOW_DELAY);
        }

        raw.bind(&bind_addr.into())?;
        let std_sock: std::net::UdpSocket = raw.into();
        let socket = UdpSocket::from_std(std_sock)?;

        Ok(Self {
            socket,
            cipher: UdpCipher::new(session_key),
            next_seq: AtomicU64::new(1),
        })
    }

    pub fn local_addr(&self) -> SynkResult<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Encrypt and transmit a single `InputDatagram` using only stack memory.
    pub async fn send_input(&self, target: SocketAddr, packet: &InputDatagram) -> SynkResult<u64> {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let plain = packet.to_bytes();
        let mut wire = [0u8; INPUT_DATAGRAM_WIRE_LEN];
        let wire_len = self.cipher.seal_into(seq, &plain, &mut wire)?;
        self.socket.send_to(&wire[..wire_len], target).await?;
        Ok(seq)
    }

    /// Receive, authenticate, replay-check, and decode the next `InputDatagram`.
    pub async fn recv_input(
        &self,
        replay: &mut ReplayWindow,
    ) -> SynkResult<(u64, SocketAddr, InputDatagram)> {
        let mut wire = [0u8; INPUT_DATAGRAM_WIRE_LEN + 16];
        let (len, from) = self.socket.recv_from(&mut wire).await?;

        let mut plain = [0u8; INPUT_DATAGRAM_PLAIN_LEN];
        let (seq, plain_len) = self.cipher.open_into(&wire[..len], replay, &mut plain)?;
        let datagram = InputDatagram::from_bytes(&plain[..plain_len])?;
        Ok((seq, from, datagram))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn encrypted_udp_loopback_roundtrip() {
        let key = UdpSessionKey::generate();
        let server = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &key).unwrap();
        let client = EncryptedUdpChannel::bind("127.0.0.1:0".parse().unwrap(), &key).unwrap();

        let server_addr = server.local_addr().unwrap();
        let sent = InputDatagram::pointer_move(42_000, 12, -8);

        let seq_sent = client.send_input(server_addr, &sent).await.unwrap();
        let mut replay = ReplayWindow::new();
        let (seq_recv, _, received) = server.recv_input(&mut replay).await.unwrap();

        assert_eq!(seq_sent, seq_recv);
        assert_eq!(sent, received);
    }
}
