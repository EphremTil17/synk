//! LAN discovery: listens for host beacons and forgets hosts that stop sending them. The engine
//! runs it only while no session is connected.

use std::future::{pending, Future};
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use synk_core::discovery::{DiscoverySocket, DEFAULT_DISCOVERY_PORT};
use tokio::time::sleep;
use tracing::{debug, info, warn};

use crate::engine::Shared;

const BIND_RETRY: Duration = Duration::from_secs(5);
/// How long cached local interface addresses are reused before refreshing via the OS.
const LOCAL_ADDRS_TTL: Duration = Duration::from_secs(2);

/// Tracks this device's own interface IP addresses so beacons from loopback or from the phone
/// itself are dropped before reaching `HostList`.
pub(crate) struct LocalAddrs {
    read: fn() -> Vec<IpAddr>,
    cached: Vec<IpAddr>,
    refreshed_at: Option<Instant>,
    #[cfg(test)]
    override_addrs: Option<Vec<IpAddr>>,
}

impl LocalAddrs {
    pub(crate) fn system() -> Self {
        Self {
            read: local_addresses,
            cached: Vec::new(),
            refreshed_at: None,
            #[cfg(test)]
            override_addrs: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_override(&mut self, addrs: Vec<IpAddr>) {
        self.override_addrs = Some(addrs);
    }

    /// True when `ip` is loopback, unspecified, or one of this device's own interface addresses.
    pub(crate) fn is_self_or_loopback(&mut self, ip: IpAddr, now: Instant) -> bool {
        let ip = ip.to_canonical();
        if ip.is_loopback() || ip.is_unspecified() {
            return true;
        }
        #[cfg(test)]
        if let Some(addrs) = &self.override_addrs {
            return addrs.iter().any(|own| own.to_canonical() == ip);
        }
        let stale = self
            .refreshed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= LOCAL_ADDRS_TTL);
        if stale {
            self.cached = (self.read)();
            self.refreshed_at = Some(now);
        }
        self.cached.iter().any(|own| own.to_canonical() == ip)
    }
}

/// All IPv4 and IPv6 addresses currently assigned to this Android device's interfaces via
/// Bionic's `getifaddrs`.
#[cfg(target_os = "android")]
fn local_addresses() -> Vec<IpAddr> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::ptr::null_mut;

    let mut head: *mut libc::ifaddrs = null_mut();
    // SAFETY: `head` is a valid out-pointer; on success `freeifaddrs` releases the list below.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 || head.is_null() {
        return Vec::new();
    }
    let mut addrs = Vec::new();
    let mut cur = head;
    // SAFETY: walks the linked list returned by `getifaddrs` until null, inspecting `sa_family`
    // before reading the matching sockaddr struct with unaligned reads.
    unsafe {
        while !cur.is_null() {
            let ifa = &*cur;
            if !ifa.ifa_addr.is_null() {
                let family = i32::from((*ifa.ifa_addr).sa_family);
                if family == libc::AF_INET {
                    let sin = ifa.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                    addrs.push(IpAddr::V4(ip));
                } else if family == libc::AF_INET6 {
                    let sin6 = ifa.ifa_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                    let ip = Ipv6Addr::from(sin6.sin6_addr.s6_addr);
                    addrs.push(IpAddr::V6(ip).to_canonical());
                }
            }
            cur = ifa.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    addrs
}

#[cfg(not(target_os = "android"))]
const fn local_addresses() -> Vec<IpAddr> {
    Vec::new()
}

/// Starts the listener for `Shared`; the engine keeps one so that tests can swap it out.
pub(crate) type Runner = fn(Arc<Shared>) -> Pin<Box<dyn Future<Output = ()> + Send>>;

pub(crate) fn runner(shared: Arc<Shared>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(run(shared))
}

async fn run(shared: Arc<Shared>) {
    let socket = loop {
        match DiscoverySocket::bind(DEFAULT_DISCOVERY_PORT) {
            Ok(socket) => break socket,
            Err(err) => {
                warn!(error = %err, "LAN discovery cannot bind its UDP port, retrying");
                sleep(BIND_RETRY).await;
            }
        }
    };
    info!(port = DEFAULT_DISCOVERY_PORT, "listening for host beacons");

    loop {
        tokio::select! {
            received = socket.recv_next() => match received {
                Ok(announcement) => shared.host_seen(announcement),
                Err(err) => debug!(error = %err, "ignored a malformed discovery packet"),
            },
            () = wait_until(shared.next_host_wake()) => shared.tick_hosts(),
        }
    }
}

/// Sleep until `deadline`; forever when there is none.
async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => pending().await,
    }
}
