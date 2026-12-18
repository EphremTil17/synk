//! Network adapter queries for discovery: one directed broadcast address per usable IPv4 adapter.

use std::net::{Ipv4Addr, SocketAddr};
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
    IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, IP_ADAPTER_ADDRESSES_LH,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

/// How long the adapter list is trusted before it is read again.
const REFRESH_EVERY: Duration = Duration::from_secs(30);

/// The broadcast targets from the last adapter listing, so the adapters are not enumerated on every
/// beacon: the list is read again after `REFRESH_EVERY` or once a send has failed.
#[derive(Default)]
pub(crate) struct BroadcastTargets {
    targets: Vec<SocketAddr>,
    listed_at: Option<Instant>,
}

impl BroadcastTargets {
    pub(crate) fn needs_refresh(&self, now: Instant) -> bool {
        self.listed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= REFRESH_EVERY)
    }

    pub(crate) fn replace(&mut self, targets: Vec<SocketAddr>, now: Instant) {
        self.targets = targets;
        self.listed_at = Some(now);
    }

    /// Read the adapters again at the next opportunity (a send just failed, so the list may be stale).
    pub(crate) const fn invalidate(&mut self) {
        self.listed_at = None;
    }

    pub(crate) fn targets(&self) -> &[SocketAddr] {
        &self.targets
    }
}

/// The broadcast address of the subnet `ip`/`prefix_len`.
pub(super) fn directed_broadcast(ip: Ipv4Addr, prefix_len: u8) -> Ipv4Addr {
    let host_bits = u32::MAX.checked_shr(u32::from(prefix_len)).unwrap_or(0);
    Ipv4Addr::from(u32::from(ip) | host_bits)
}

/// Directed broadcast targets on `port` for every IPv4 adapter that is up, excluding loopback and
/// tunnels. Empty when the adapters cannot be listed; the caller then falls back to the limited
/// broadcast address.
pub(super) fn broadcast_targets(port: u16) -> Vec<SocketAddr> {
    let mut targets = Vec::new();
    for (ip, prefix_len) in ipv4_addresses() {
        let target = SocketAddr::new(directed_broadcast(ip, prefix_len).into(), port);
        if prefix_len < 32 && !targets.contains(&target) {
            targets.push(target);
        }
    }
    targets
}

fn ipv4_addresses() -> Vec<(Ipv4Addr, u8)> {
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    adapter_list(flags).map_or_else(Vec::new, |storage| read_adapters(storage.as_ptr().cast()))
}

/// The IPv4 adapter list `GetAdaptersAddresses` fills in with `flags`, in 8-byte aligned storage
/// (it is a chain of structs holding pointers): the first `IP_ADAPTER_ADDRESSES_LH` is at its
/// start. `None` when the adapters cannot be listed.
pub(super) fn adapter_list(flags: u32) -> Option<Vec<u64>> {
    adapter_list_family(u32::from(AF_INET), flags)
}

/// Like [`adapter_list`], for an explicit address family (`AF_INET`, `AF_UNSPEC`, etc.).
#[expect(
    clippy::cast_possible_truncation,
    reason = "the buffer is a few kilobytes, far below the 4 GiB a u32 holds"
)]
pub(super) fn adapter_list_family(family: u32, flags: u32) -> Option<Vec<u64>> {
    let mut storage: Vec<u64> = vec![0; 4096 / 8];
    for _ in 0..3 {
        let mut size = (storage.len() * 8) as u32;
        // SAFETY: `storage` is at least `size` bytes and 8-byte aligned.
        let status = unsafe {
            GetAdaptersAddresses(
                family,
                flags,
                null_mut(),
                storage.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &raw mut size,
            )
        };
        match status {
            0 => return Some(storage),
            ERROR_BUFFER_OVERFLOW => storage.resize((size as usize).div_ceil(8), 0),
            _ => return None,
        }
    }
    None
}

#[expect(
    clippy::cast_ptr_alignment,
    reason = "Windows lays each address out on an aligned boundary inside the 8-byte-aligned buffer, and `sa_family` was checked to be AF_INET"
)]
fn read_adapters(first: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<(Ipv4Addr, u8)> {
    let mut found = Vec::new();
    let mut adapter = first;
    // SAFETY: the list was filled in by `GetAdaptersAddresses` and its storage outlives this walk.
    unsafe {
        while !adapter.is_null() {
            let a = &*adapter;
            if a.OperStatus == IfOperStatusUp
                && a.IfType != IF_TYPE_SOFTWARE_LOOPBACK
                && a.IfType != IF_TYPE_TUNNEL
            {
                let mut unicast = a.FirstUnicastAddress;
                while !unicast.is_null() {
                    let u = &*unicast;
                    let sockaddr = u.Address.lpSockaddr;
                    if !sockaddr.is_null() && (*sockaddr).sa_family == AF_INET {
                        let v4 = &*sockaddr.cast::<SOCKADDR_IN>();
                        let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr));
                        found.push((ip, u.OnLinkPrefixLength));
                    }
                    unicast = u.Next;
                }
            }
            adapter = a.Next;
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directed_broadcast_sets_the_host_bits() {
        let b = |ip: [u8; 4], prefix| directed_broadcast(Ipv4Addr::from(ip), prefix);
        assert_eq!(b([192, 168, 1, 37], 24), Ipv4Addr::new(192, 168, 1, 255));
        assert_eq!(b([10, 168, 77, 5], 22), Ipv4Addr::new(10, 168, 79, 255));
        assert_eq!(b([172, 16, 0, 1], 12), Ipv4Addr::new(172, 31, 255, 255));
        assert_eq!(b([10, 0, 0, 1], 0), Ipv4Addr::BROADCAST);
        assert_eq!(b([10, 0, 0, 1], 32), Ipv4Addr::new(10, 0, 0, 1));
    }

    #[test]
    fn the_target_list_is_read_again_after_thirty_seconds_or_a_failed_send() {
        let start = Instant::now();
        let target: SocketAddr = "192.168.1.255:41720".parse().unwrap();
        let mut cache = BroadcastTargets::default();
        assert!(cache.needs_refresh(start), "nothing listed yet");

        cache.replace(vec![target], start);
        assert_eq!(cache.targets(), [target]);
        assert!(!cache.needs_refresh(start + Duration::from_secs(29)));
        assert!(cache.needs_refresh(start + Duration::from_secs(30)));

        cache.replace(vec![target], start);
        cache.invalidate();
        assert!(cache.needs_refresh(start + Duration::from_secs(1)));
        assert_eq!(
            cache.targets(),
            [target],
            "the old list is used until the new one arrives"
        );
    }

    #[test]
    fn listing_adapters_does_not_crash_and_skips_loopback() {
        let targets = broadcast_targets(41720);
        assert!(targets.iter().all(|t| t.port() == 41720));
        assert!(targets.iter().all(|t| !t.ip().is_loopback()));
    }
}
