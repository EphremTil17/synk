use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::error::{SynkError, SynkResult};
use crate::protocol::{PROTOCOL_MAGIC, PROTOCOL_VERSION};

const BEACON_KIND: u8 = 0xD1;
const MAX_BEACON_BYTES: usize = 256;

/// Lightweight unauthenticated LAN discovery announcement.
///
/// Only advertises public metadata; trust is ALWAYS established via mTLS 1.3 + SAS pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryBeacon {
    pub device_id: String,
    pub device_name: String,
    pub control_port: u16,
}

/// A beacon received from a peer on the local network along with its source IP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAnnouncement {
    pub source_ip: IpAddr,
    pub beacon: DiscoveryBeacon,
}

impl DiscoveryBeacon {
    pub fn encode(&self) -> SynkResult<Vec<u8>> {
        let id_bytes = self.device_id.as_bytes();
        let name_bytes = self.device_name.as_bytes();
        if id_bytes.len() > 64 || name_bytes.len() > 64 {
            return Err(SynkError::Protocol(
                "discovery device_id or device_name exceeds 64 bytes".to_string(),
            ));
        }

        let mut buf = Vec::with_capacity(8 + id_bytes.len() + name_bytes.len());
        buf.extend_from_slice(&PROTOCOL_MAGIC);
        buf.push(PROTOCOL_VERSION);
        buf.push(BEACON_KIND);
        buf.extend_from_slice(&self.control_port.to_be_bytes());
        buf.push(id_bytes.len() as u8);
        buf.extend_from_slice(id_bytes);
        buf.push(name_bytes.len() as u8);
        buf.extend_from_slice(name_bytes);
        Ok(buf)
    }

    pub fn decode(bytes: &[u8]) -> SynkResult<Self> {
        if bytes.len() < 8 {
            return Err(SynkError::Protocol("beacon too short".to_string()));
        }
        if bytes[0..2] != PROTOCOL_MAGIC || bytes[2] != PROTOCOL_VERSION || bytes[3] != BEACON_KIND
        {
            return Err(SynkError::Protocol("not a valid Synk v1 beacon".to_string()));
        }

        let control_port = u16::from_be_bytes([bytes[4], bytes[5]]);
        let id_len = bytes[6] as usize;
        let id_end = 7 + id_len;
        if bytes.len() < id_end + 1 {
            return Err(SynkError::Protocol("truncated beacon device_id".to_string()));
        }
        let device_id = String::from_utf8(bytes[7..id_end].to_vec())
            .map_err(|_| SynkError::Protocol("invalid UTF-8 in beacon device_id".to_string()))?;

        let name_len = bytes[id_end] as usize;
        let name_start = id_end + 1;
        let name_end = name_start + name_len;
        if bytes.len() != name_end {
            return Err(SynkError::Protocol("truncated or extra bytes in beacon".to_string()));
        }
        let device_name = String::from_utf8(bytes[name_start..name_end].to_vec())
            .map_err(|_| SynkError::Protocol("invalid UTF-8 in beacon device_name".to_string()))?;

        Ok(Self {
            device_id,
            device_name,
            control_port,
        })
    }
}

/// Async UDP broadcast socket used to advertise and discover Synk peers on the LAN.
pub struct DiscoverySocket {
    socket: UdpSocket,
    discovery_port: u16,
}

impl DiscoverySocket {
    pub fn bind(discovery_port: u16) -> SynkResult<Self> {
        let raw = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        raw.set_reuse_address(true)?;
        raw.set_broadcast(true)?;
        raw.set_nonblocking(true)?;

        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), discovery_port);
        raw.bind(&addr.into())?;

        let std_sock: std::net::UdpSocket = raw.into();
        let socket = UdpSocket::from_std(std_sock)?;
        Ok(Self {
            socket,
            discovery_port,
        })
    }

    /// Broadcast a discovery beacon to `255.255.255.255:<discovery_port>`.
    pub async fn broadcast(&self, beacon: &DiscoveryBeacon) -> SynkResult<()> {
        let encoded = beacon.encode()?;
        let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), self.discovery_port);
        self.socket.send_to(&encoded, target).await?;
        Ok(())
    }

    /// Wait for the next valid Synk discovery beacon on the LAN.
    pub async fn recv_next(&self) -> SynkResult<PeerAnnouncement> {
        let mut buf = [0u8; MAX_BEACON_BYTES];
        let (len, from) = self.socket.recv_from(&mut buf).await?;
        let beacon = DiscoveryBeacon::decode(&buf[..len])?;
        Ok(PeerAnnouncement {
            source_ip: from.ip(),
            beacon,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_discovery_beacon() {
        let beacon = DiscoveryBeacon {
            device_id: "abc123".to_string(),
            device_name: "Pixel 10 Pro XL".to_string(),
            control_port: 41721,
        };
        let encoded = beacon.encode().expect("encode beacon");
        let decoded = DiscoveryBeacon::decode(&encoded).expect("decode beacon");
        assert_eq!(beacon, decoded);
    }
}
