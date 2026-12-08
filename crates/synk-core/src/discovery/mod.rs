//! Local-area-network (LAN) device discovery branch.

pub mod beacon;

pub use beacon::{DiscoveryBeacon, DiscoverySocket, PeerAnnouncement};
