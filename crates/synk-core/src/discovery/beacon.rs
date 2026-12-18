use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use crate::error::{SynkError, SynkResult};
use crate::protocol::{PROTOCOL_MAGIC, PROTOCOL_VERSION};

/// UDP port of the discovery beacons: the host broadcasts to it and the phone listens on it.
pub const DEFAULT_DISCOVERY_PORT: u16 = 41720;
const BEACON_KIND: u8 = 0xD1;
/// Largest datagram a beacon can occupy.
pub const MAX_BEACON_BYTES: usize = 256;
const MAX_ID_BYTES: usize = 64;
const MAX_NAME_BYTES: usize = 64;

/// Lightweight unauthenticated LAN discovery announcement.
///
/// Only advertises public metadata; trust is ALWAYS established via mTLS 1.3 + SAS pairing.
/// Every field is attacker-controlled input to whoever receives it: treat it as a display label
/// and a connection hint, never as identity.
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
    /// The protocol version the peer announced (equal to `PROTOCOL_VERSION` when it can talk to us).
    pub protocol_version: u8,
}

impl DiscoveryBeacon {
    /// Encode into `buf` (stamped with this build's `PROTOCOL_VERSION`) and return the encoded length.
    ///
    /// A `device_name` longer than 64 bytes is cut at a char boundary so the beacon always fits;
    /// a `device_id` longer than 64 bytes is an error.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "device_id is checked above and device_name is cut, both to at most 64 bytes"
    )]
    pub fn encode_into(&self, buf: &mut [u8; MAX_BEACON_BYTES]) -> SynkResult<usize> {
        let id_bytes = self.device_id.as_bytes();
        if id_bytes.len() > MAX_ID_BYTES {
            return Err(SynkError::Protocol(
                "discovery device_id exceeds 64 bytes".to_string(),
            ));
        }
        let mut name_len = self.device_name.len().min(MAX_NAME_BYTES);
        while !self.device_name.is_char_boundary(name_len) {
            name_len -= 1;
        }
        let name_bytes = &self.device_name.as_bytes()[..name_len];

        buf[0..2].copy_from_slice(&PROTOCOL_MAGIC);
        buf[2] = PROTOCOL_VERSION;
        buf[3] = BEACON_KIND;
        buf[4..6].copy_from_slice(&self.control_port.to_be_bytes());
        buf[6] = id_bytes.len() as u8;
        let name_len_at = 7 + id_bytes.len();
        buf[7..name_len_at].copy_from_slice(id_bytes);
        buf[name_len_at] = name_bytes.len() as u8;
        let end = name_len_at + 1 + name_bytes.len();
        buf[name_len_at + 1..end].copy_from_slice(name_bytes);
        Ok(end)
    }

    /// Decode a beacon and the protocol version it was sent with. Any version from 1 up is accepted:
    /// the layout is the same in every version, so the caller decides whether it can talk to that peer.
    /// Extra bytes after the known fields are ignored.
    pub fn decode(bytes: &[u8]) -> SynkResult<(Self, u8)> {
        if bytes.len() < 8 {
            return Err(SynkError::Protocol("beacon too short".to_string()));
        }
        if bytes[0..2] != PROTOCOL_MAGIC || bytes[2] == 0 || bytes[3] != BEACON_KIND {
            return Err(SynkError::Protocol("not a valid Synk beacon".to_string()));
        }
        let protocol_version = bytes[2];

        let control_port = u16::from_be_bytes([bytes[4], bytes[5]]);
        let id_len = bytes[6] as usize;
        let id_end = 7 + id_len;
        if bytes.len() < id_end + 1 {
            return Err(SynkError::Protocol(
                "truncated beacon device_id".to_string(),
            ));
        }
        let device_id = String::from_utf8(bytes[7..id_end].to_vec())
            .map_err(|_| SynkError::Protocol("invalid UTF-8 in beacon device_id".to_string()))?;

        let name_len = bytes[id_end] as usize;
        let name_start = id_end + 1;
        let name_end = name_start + name_len;
        // Bytes after the name are a newer peer's additions and are ignored.
        if bytes.len() < name_end {
            return Err(SynkError::Protocol("truncated beacon".to_string()));
        }
        let device_name = String::from_utf8(bytes[name_start..name_end].to_vec())
            .map_err(|_| SynkError::Protocol("invalid UTF-8 in beacon device_name".to_string()))?;

        Ok((
            Self {
                device_id,
                device_name,
                control_port,
            },
            protocol_version,
        ))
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
        let target = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), self.discovery_port);
        self.broadcast_to(beacon, &[target]).await
    }

    /// Send a discovery beacon to every address in `targets` (for example one directed
    /// broadcast address per network adapter).
    ///
    /// The beacon is encoded once. A target that fails does not stop the others: the call
    /// succeeds when at least one send did, and returns the last error when all of them failed.
    pub async fn broadcast_to(
        &self,
        beacon: &DiscoveryBeacon,
        targets: &[SocketAddr],
    ) -> SynkResult<()> {
        let mut buf = [0u8; MAX_BEACON_BYTES];
        let len = beacon.encode_into(&mut buf)?;
        let mut sent_any = targets.is_empty();
        let mut last_err = None;
        for target in targets {
            match self.socket.send_to(&buf[..len], target).await {
                Ok(_) => sent_any = true,
                Err(err) => last_err = Some(err),
            }
        }
        match last_err {
            Some(err) if !sent_any => Err(err.into()),
            _ => Ok(()),
        }
    }

    /// Wait for the next valid Synk discovery beacon on the LAN.
    pub async fn recv_next(&self) -> SynkResult<PeerAnnouncement> {
        let mut buf = [0u8; MAX_BEACON_BYTES];
        let (len, from) = self.socket.recv_from(&mut buf).await?;
        let (beacon, protocol_version) = DiscoveryBeacon::decode(&buf[..len])?;
        Ok(PeerAnnouncement {
            source_ip: from.ip(),
            beacon,
            protocol_version,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn beacon(name: &str) -> DiscoveryBeacon {
        DiscoveryBeacon {
            device_id: "abc123".to_string(),
            device_name: name.to_string(),
            control_port: 41721,
        }
    }

    fn encoded(beacon: &DiscoveryBeacon) -> SynkResult<Vec<u8>> {
        let mut buf = [0u8; MAX_BEACON_BYTES];
        let len = beacon.encode_into(&mut buf)?;
        Ok(buf[..len].to_vec())
    }

    #[test]
    fn roundtrip_discovery_beacon() {
        let beacon = beacon("Pixel 10 Pro XL");
        let bytes = encoded(&beacon).expect("encode beacon");
        let (decoded, version) = DiscoveryBeacon::decode(&bytes).expect("decode beacon");
        assert_eq!(beacon, decoded);
        assert_eq!(version, PROTOCOL_VERSION);
    }

    #[test]
    fn older_and_newer_versions_decode_with_their_version() {
        let good = encoded(&beacon("pc")).unwrap();
        for version in [1u8, 2, 3, 255] {
            let mut bytes = good.clone();
            bytes[2] = version;
            let (decoded, got) = DiscoveryBeacon::decode(&bytes).unwrap();
            assert_eq!((decoded, got), (beacon("pc"), version));
        }
        let mut zero = good;
        zero[2] = 0;
        assert!(DiscoveryBeacon::decode(&zero).is_err());
    }

    #[test]
    fn no_prefix_and_no_single_byte_flip_of_a_beacon_panics() {
        let good = encoded(&beacon("Pixel \u{65e5}")).unwrap();
        for len in 0..=good.len() {
            let _ = DiscoveryBeacon::decode(&good[..len]);
        }
        for at in 0..good.len() {
            for bit in 0..8 {
                let mut bytes = good.clone();
                bytes[at] ^= 1 << bit;
                let _ = DiscoveryBeacon::decode(&bytes);
            }
        }
    }

    #[test]
    fn name_of_exactly_64_bytes_is_kept_whole() {
        let name = "n".repeat(64);
        let (decoded, _) = DiscoveryBeacon::decode(&encoded(&beacon(&name)).unwrap()).unwrap();
        assert_eq!(decoded.device_name, name);
    }

    #[test]
    fn long_multibyte_name_is_cut_at_a_char_boundary() {
        for unit in ["\u{65e5}", "\u{e9}", "\u{1F600}", "a\u{301}"] {
            let name = unit.repeat(2_000 / unit.chars().count());
            assert!(name.chars().count() >= 500);
            let bytes = encoded(&beacon(&name)).expect("long names must still encode");
            assert!(bytes.len() <= MAX_BEACON_BYTES);
            let (decoded, _) = DiscoveryBeacon::decode(&bytes).expect("decode truncated beacon");
            assert!(!decoded.device_name.is_empty() && decoded.device_name.len() <= 64);
            assert!(name.starts_with(&decoded.device_name), "unit {unit:?}");
            assert!(
                64 - decoded.device_name.len() < unit.len(),
                "unit {unit:?}: cut no earlier than the last char that fits"
            );
        }
    }

    #[test]
    fn oversized_device_id_is_still_an_error() {
        let mut b = beacon("pc");
        b.device_id = "i".repeat(65);
        assert!(encoded(&b).is_err());
    }

    /// The beacon decoder of protocol 3, exact length and all: what a 0.4.0 phone runs.
    fn decode_v3(bytes: &[u8]) -> Option<(String, String, u16, u8)> {
        if bytes.len() < 8 || bytes[0..2] != PROTOCOL_MAGIC || bytes[2] == 0 || bytes[3] != 0xD1 {
            return None;
        }
        let id_end = 7 + bytes[6] as usize;
        let name_end = id_end + 1 + *bytes.get(id_end)? as usize;
        if bytes.len() != name_end {
            return None;
        }
        Some((
            String::from_utf8(bytes[7..id_end].to_vec()).ok()?,
            String::from_utf8(bytes[id_end + 1..name_end].to_vec()).ok()?,
            u16::from_be_bytes([bytes[4], bytes[5]]),
            bytes[2],
        ))
    }

    #[test]
    fn a_v4_beacon_keeps_the_v3_layout_so_a_0_4_0_phone_lists_it() {
        for name in ["pc", "Ünïcode PC", &"n".repeat(64)] {
            let bytes = encoded(&beacon(name)).unwrap();
            assert_eq!(
                decode_v3(&bytes),
                Some((
                    "abc123".to_string(),
                    name.to_string(),
                    41721,
                    PROTOCOL_VERSION
                ))
            );
        }
    }

    #[test]
    fn bytes_after_the_known_fields_are_ignored() {
        let good = encoded(&beacon("pc")).unwrap();
        let mut extra = good.clone();
        extra.extend_from_slice(&[0, 0xFF, 7]);
        assert_eq!(
            DiscoveryBeacon::decode(&extra).unwrap(),
            DiscoveryBeacon::decode(&good).unwrap()
        );
    }

    #[test]
    fn decode_stays_strict() {
        let good = encoded(&beacon("pc")).unwrap();
        assert!(DiscoveryBeacon::decode(&good[..good.len() - 1]).is_err());
        let mut bad_kind = good.clone();
        bad_kind[3] ^= 1;
        assert!(DiscoveryBeacon::decode(&bad_kind).is_err());
        let mut bad_utf8 = good.clone();
        *bad_utf8.last_mut().unwrap() = 0xFF;
        assert!(DiscoveryBeacon::decode(&bad_utf8).is_err());
        assert!(DiscoveryBeacon::decode(&good[..7]).is_err());
    }

    #[tokio::test]
    async fn broadcast_to_reaches_every_target_and_survives_a_bad_one() {
        let rx_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rx_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = DiscoverySocket::bind(0).unwrap();
        let unroutable: SocketAddr = "0.0.0.0:0".parse().unwrap();
        let targets = [
            rx_a.local_addr().unwrap(),
            unroutable,
            rx_b.local_addr().unwrap(),
        ];

        let b = beacon(&"\u{65e5}".repeat(100));
        tx.broadcast_to(&b, &targets)
            .await
            .expect("one good target is enough");
        for rx in [&rx_a, &rx_b] {
            let mut buf = [0u8; MAX_BEACON_BYTES];
            let (len, _) = rx.recv_from(&mut buf).await.unwrap();
            let (got, _) = DiscoveryBeacon::decode(&buf[..len]).unwrap();
            assert!(b.device_name.starts_with(&got.device_name));
            assert_eq!(got.control_port, 41721);
        }

        assert!(tx.broadcast_to(&b, &[unroutable]).await.is_err());
        tx.broadcast_to(&b, &[])
            .await
            .expect("no targets is not an error");
    }
}
