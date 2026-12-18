//! The hosts the phone has heard beacons from. Beacons are unauthenticated and anyone on the LAN
//! can send them, so the unpaired rows are bounded (a paired PC is never evicted), a live row cannot
//! be moved to another address, and `HostsChanged` is rate limited. Every method takes the current time so tests can drive it.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use synk_core::discovery::PeerAnnouncement;
use synk_core::protocol::PROTOCOL_VERSION;

use crate::engine::DiscoveredHost;

/// A host disappears after this long without a beacon.
pub(crate) const HOST_EXPIRY: Duration = Duration::from_secs(10);
/// At most this many unpaired hosts are kept; a new one evicts the least recently seen.
pub(crate) const MAX_HOSTS: usize = 32;
/// One source address holds at most this many unpaired rows; a new one evicts that address's least
/// recently seen, so forged ids from one address cannot fill `MAX_HOSTS`.
pub(crate) const MAX_HOSTS_PER_IP: usize = 4;
/// `HostsChanged` goes out at most twice a second.
const EVENT_GAP: Duration = Duration::from_millis(500);

struct Seen {
    host: DiscoveredHost,
    last_seen: Instant,
}

pub(crate) struct HostList {
    hosts: HashMap<String, Seen>,
    last_emit: Option<Instant>,
    /// A change happened that no `HostsChanged` has announced yet.
    dirty: bool,
}

impl HostList {
    pub(crate) fn new() -> Self {
        Self {
            hosts: HashMap::new(),
            last_emit: None,
            dirty: false,
        }
    }

    /// Record a beacon. `trusted` is true when the beacon's id is a paired PC: such a row never
    /// counts against a cap and is never evicted. True when `HostsChanged` should be pushed now; a
    /// change that arrives too soon after the last one is announced by a later `tick`.
    pub(crate) fn seen(
        &mut self,
        announcement: PeerAnnouncement,
        trusted: bool,
        now: Instant,
    ) -> bool {
        let beacon = announcement.beacon;
        let ip = announcement.source_ip.to_string();
        let update_needed = update_needed(announcement.protocol_version);
        let changed = match self.hosts.get_mut(&beacon.device_id) {
            // The row's address is held while it is still beaconing: a beacon for its id from
            // another address is ignored, not even counted as a sign of life.
            Some(seen)
                if seen.host.ip != ip
                    && now.saturating_duration_since(seen.last_seen) < HOST_EXPIRY =>
            {
                return false;
            }
            // An expired row moving to another address is a new row there.
            Some(seen) if seen.host.ip != ip => {
                self.hosts.remove(&beacon.device_id);
                return self.insert_fresh(beacon, ip, update_needed, trusted, now);
            }
            Some(seen) => {
                seen.last_seen = now;
                let host = &mut seen.host;
                host.is_trusted = trusted;
                let same = host.device_name == beacon.device_name
                    && host.control_port == beacon.control_port
                    && host.update_needed == update_needed;
                if !same {
                    host.device_name = beacon.device_name;
                    host.control_port = beacon.control_port;
                    host.update_needed = update_needed;
                }
                !same
            }
            None => return self.insert_fresh(beacon, ip, update_needed, trusted, now),
        };
        if changed {
            self.dirty = true;
        }
        self.flush(now)
    }

    /// Drop hosts that went quiet. True when `HostsChanged` should be pushed now.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        self.expire(now);
        self.flush(now)
    }

    /// When `tick` next has something to do: an announcement that is waiting for its turn, or the
    /// next host to expire. `None` for an empty, settled list, so an idle phone sets no timer.
    pub(crate) fn next_wake(&self) -> Option<Instant> {
        let announce = if self.dirty {
            self.last_emit.map(|at| at + EVENT_GAP)
        } else {
            None
        };
        let expire = self.hosts.values().map(|s| s.last_seen + HOST_EXPIRY).min();
        [announce, expire].into_iter().flatten().min()
    }

    /// The hosts heard from within the expiry time.
    pub(crate) fn live(&self, now: Instant) -> impl Iterator<Item = &DiscoveredHost> {
        self.hosts
            .values()
            .filter(move |s| now.saturating_duration_since(s.last_seen) < HOST_EXPIRY)
            .map(|s| &s.host)
    }

    /// The `update_needed` value for connecting to `ip:port`: `""` unless every live row at that
    /// address reports an incompatible version. A beacon is unauthenticated, so one forged row cannot
    /// block a connect on its own; a PC that really is incompatible fails the handshake instead.
    pub(crate) fn update_needed_at(&self, ip: &str, port: u16, now: Instant) -> &'static str {
        let mut needed = "";
        for host in self
            .live(now)
            .filter(|h| h.ip == ip && h.control_port == port)
        {
            if host.update_needed.is_empty() {
                return "";
            }
            needed = host.update_needed;
        }
        needed
    }

    /// Make room for one more unpaired row from `ip`: drop expired rows, then evict the least
    /// recently seen unpaired row from `ip` when it holds `MAX_HOSTS_PER_IP`, and the least recently
    /// seen unpaired row anywhere when there are `MAX_HOSTS`.
    fn make_room(&mut self, ip: &str, now: Instant) {
        self.expire(now);
        self.evict_oldest_if_full(|s| s.host.ip == ip, MAX_HOSTS_PER_IP);
        self.evict_oldest_if_full(|_| true, MAX_HOSTS);
    }

    fn evict_oldest_if_full(&mut self, mut within: impl FnMut(&Seen) -> bool, cap: usize) {
        let mut count = 0;
        let mut oldest: Option<(&String, Instant)> = None;
        for (id, seen) in self
            .hosts
            .iter()
            .filter(|(_, s)| !s.host.is_trusted && within(s))
        {
            count += 1;
            if oldest.is_none_or(|(_, at)| seen.last_seen < at) {
                oldest = Some((id, seen.last_seen));
            }
        }
        if count < cap {
            return;
        }
        if let Some(id) = oldest.map(|(id, _)| id.clone()) {
            self.hosts.remove(&id);
            self.dirty = true;
        }
    }

    fn insert_fresh(
        &mut self,
        beacon: synk_core::discovery::DiscoveryBeacon,
        ip: String,
        update_needed: &'static str,
        trusted: bool,
        now: Instant,
    ) -> bool {
        if !trusted {
            self.make_room(&ip, now);
        }
        self.hosts.insert(
            beacon.device_id.clone(),
            Seen {
                host: DiscoveredHost {
                    device_id: beacon.device_id,
                    device_name: beacon.device_name,
                    ip,
                    control_port: beacon.control_port,
                    is_trusted: trusted,
                    update_needed,
                },
                last_seen: now,
            },
        );
        self.dirty = true;
        self.flush(now)
    }

    fn expire(&mut self, now: Instant) {
        let before = self.hosts.len();
        self.hosts
            .retain(|_, s| now.saturating_duration_since(s.last_seen) < HOST_EXPIRY);
        if self.hosts.len() != before {
            self.dirty = true;
        }
    }

    fn flush(&mut self, now: Instant) -> bool {
        let too_soon = self
            .last_emit
            .is_some_and(|at| now.saturating_duration_since(at) < EVENT_GAP);
        if !self.dirty || too_soon {
            return false;
        }
        self.dirty = false;
        self.last_emit = Some(now);
        true
    }
}

/// `""` for a host on our protocol version, `"pc"` when the PC is older, `"phone"` when it is newer.
fn update_needed(host_version: u8) -> &'static str {
    match host_version.cmp(&PROTOCOL_VERSION) {
        std::cmp::Ordering::Equal => "",
        std::cmp::Ordering::Less => "pc",
        std::cmp::Ordering::Greater => "phone",
    }
}

#[cfg(test)]
mod tests {
    use synk_core::discovery::DiscoveryBeacon;

    use super::*;

    fn beacon(id: &str, name: &str, ip: &str, port: u16) -> PeerAnnouncement {
        versioned(id, name, ip, port, PROTOCOL_VERSION)
    }

    fn versioned(id: &str, name: &str, ip: &str, port: u16, version: u8) -> PeerAnnouncement {
        PeerAnnouncement {
            source_ip: ip.parse().unwrap(),
            beacon: DiscoveryBeacon {
                device_id: id.to_owned(),
                device_name: name.to_owned(),
                control_port: port,
            },
            protocol_version: version,
        }
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    fn names(list: &HostList, now: Instant) -> Vec<String> {
        let mut names: Vec<String> = list.live(now).map(|h| h.device_name.clone()).collect();
        names.sort();
        names
    }

    #[test]
    fn only_real_changes_are_reported() {
        let base = Instant::now();
        let mut list = HostList::new();
        assert!(list.seen(beacon("pc-1", "Desk", "10.0.0.2", 41721), false, base));
        assert!(
            !list.seen(
                beacon("pc-1", "Desk", "10.0.0.2", 41721),
                false,
                at(base, 600)
            ),
            "an unchanged beacon"
        );
        assert!(!list.dirty);
        assert!(list.seen(
            beacon("pc-1", "Desk 2", "10.0.0.2", 41721),
            false,
            at(base, 1200)
        ));
        assert!(list.seen(
            beacon("pc-1", "Desk 2", "10.0.0.2", 5000),
            false,
            at(base, 1800)
        ));
        assert!(list.seen(
            versioned("pc-1", "Desk 2", "10.0.0.2", 5000, PROTOCOL_VERSION + 1),
            false,
            at(base, 2400)
        ));
    }

    #[test]
    fn a_flood_of_new_ids_keeps_32_hosts_and_rate_limits_the_announcements() {
        let base = Instant::now();
        let mut list = HostList::new();
        let mut announced = Vec::new();
        for i in 0..2000u64 {
            let now = at(base, i);
            let ip = format!("10.9.{}.{}", (i / 250) + 1, (i % 250) + 1);
            let mut emit = list.seen(beacon(&format!("fake-{i}"), "x", &ip, 1), false, now);
            // What the discovery loop does when its timer fires.
            if !emit && list.next_wake().is_some_and(|wake| wake <= now) {
                emit = list.tick(now);
            }
            if emit {
                announced.push(i);
            }
        }
        assert_eq!(list.hosts.len(), MAX_HOSTS);
        assert_eq!(
            announced,
            [0, 500, 1000, 1500],
            "every new id evicts the oldest, and the churn is announced at most twice a second"
        );
    }

    #[test]
    fn a_host_that_changes_every_millisecond_is_announced_twice_a_second() {
        let base = Instant::now();
        let mut list = HostList::new();
        let mut announced = Vec::new();
        for i in 0..2000u64 {
            let now = at(base, i);
            let mut emit = list.seen(
                beacon("pc-1", &format!("name-{i}"), "10.0.0.2", 1),
                false,
                now,
            );
            if !emit && list.next_wake().is_some_and(|wake| wake <= now) {
                emit = list.tick(now);
            }
            if emit {
                announced.push(i);
            }
        }
        assert_eq!(announced, [0, 500, 1000, 1500]);
    }

    #[test]
    fn a_full_list_refreshes_known_hosts_and_a_new_one_evicts_the_least_recently_seen() {
        let base = Instant::now();
        let mut list = HostList::new();
        for i in 0..MAX_HOSTS {
            let ip = format!("10.0.0.{}", i + 1);
            list.seen(
                beacon(&format!("pc-{i}"), "n", &ip, 1),
                false,
                at(base, i as u64),
            );
        }
        assert!(list.seen(beacon("extra", "n", "10.0.1.1", 1), false, at(base, 1000)));
        assert!(list.hosts.contains_key("extra"));
        assert!(
            !list.hosts.contains_key("pc-0"),
            "pc-0 was seen least recently"
        );
        assert_eq!(list.hosts.len(), MAX_HOSTS);

        // A known host beaconing with news is refreshed and reported even while the list is full.
        assert!(list.seen(
            beacon("pc-3", "renamed", "10.0.0.4", 1),
            false,
            at(base, 2000)
        ));
        assert!(names(&list, at(base, 2000)).contains(&"renamed".to_owned()));
        assert_eq!(list.hosts.len(), MAX_HOSTS);
    }

    #[test]
    fn a_spoofed_address_does_not_move_a_host_that_keeps_beaconing() {
        let base = Instant::now();
        let mut list = HostList::new();
        list.seen(beacon("pc-1", "Desk", "10.0.0.2", 41721), false, base);

        for i in 1..=4u64 {
            let now = at(base, i * 2000);
            assert!(
                !list.seen(beacon("pc-1", "Evil", "10.6.6.6", 41721), false, now),
                "the spoof is ignored"
            );
            list.seen(
                beacon("pc-1", "Desk", "10.0.0.2", 41721),
                false,
                at(now, 1000),
            );
        }
        let hosts: Vec<_> = list.live(at(base, 9500)).collect();
        assert_eq!(hosts.len(), 1);
        assert_eq!(
            (hosts[0].ip.as_str(), hosts[0].device_name.as_str()),
            ("10.0.0.2", "Desk")
        );
    }

    #[test]
    fn a_spoofed_beacon_never_keeps_a_dead_row_alive_and_a_real_move_is_accepted_after_expiry() {
        let base = Instant::now();
        let mut list = HostList::new();
        list.seen(beacon("pc-1", "Desk", "10.0.0.2", 41721), false, base);
        for i in 1..10u64 {
            list.seen(
                beacon("pc-1", "Desk", "10.0.0.9", 41721),
                false,
                at(base, i * 1000),
            );
        }
        assert!(
            list.tick(at(base, 10_000)),
            "the real host went quiet and expired"
        );
        assert_eq!(list.live(at(base, 10_000)).count(), 0);

        // The host really moved: its beacons from the new address are taken once the old row is gone.
        assert!(list.seen(
            beacon("pc-1", "Desk", "10.0.0.9", 41721),
            false,
            at(base, 10_500)
        ));
        assert_eq!(list.live(at(base, 10_500)).next().unwrap().ip, "10.0.0.9");
    }

    #[test]
    fn rows_expire_after_ten_seconds_and_the_wake_up_time_tracks_them() {
        let base = Instant::now();
        let mut list = HostList::new();
        assert_eq!(list.next_wake(), None, "an empty list needs no timer");
        list.seen(beacon("a", "A", "10.0.0.2", 1), false, base);
        list.seen(beacon("b", "B", "10.0.0.3", 1), false, at(base, 3000));
        assert_eq!(list.next_wake(), Some(at(base, 10_000)));

        assert!(!list.tick(at(base, 9999)));
        assert!(list.tick(at(base, 10_000)));
        assert_eq!(names(&list, at(base, 10_000)), ["B"]);
        assert_eq!(list.next_wake(), Some(at(base, 13_000)));
        assert!(!list.tick(at(base, 10_001)), "nothing more to announce");
        assert!(list.tick(at(base, 13_000)));
        assert_eq!(list.next_wake(), None);
    }

    #[test]
    fn a_change_held_back_by_the_rate_limit_wakes_the_loop_when_its_turn_comes() {
        let base = Instant::now();
        let mut list = HostList::new();
        assert!(list.seen(beacon("a", "A", "10.0.0.2", 1), false, base));
        assert!(!list.seen(beacon("b", "B", "10.0.0.3", 1), false, at(base, 100)));
        assert_eq!(list.next_wake(), Some(at(base, 500)));
        assert!(!list.tick(at(base, 499)));
        assert!(list.tick(at(base, 500)));
    }

    #[test]
    fn the_protocol_version_decides_update_needed() {
        let base = Instant::now();
        let mut list = HostList::new();
        list.seen(
            versioned("same", "S", "10.0.0.1", 1, PROTOCOL_VERSION),
            false,
            base,
        );
        list.seen(
            versioned("old", "O", "10.0.0.2", 2, PROTOCOL_VERSION - 1),
            false,
            base,
        );
        list.seen(
            versioned("new", "N", "10.0.0.3", 3, PROTOCOL_VERSION + 1),
            false,
            base,
        );
        assert_eq!(list.update_needed_at("10.0.0.1", 1, base), "");
        assert_eq!(list.update_needed_at("10.0.0.2", 2, base), "pc");
        assert_eq!(list.update_needed_at("10.0.0.3", 3, base), "phone");
        assert_eq!(
            list.update_needed_at("10.0.0.3", 4, base),
            "",
            "another port"
        );
        assert_eq!(
            list.update_needed_at("10.0.0.4", 3, base),
            "",
            "unknown host"
        );
        assert_eq!(
            list.update_needed_at("10.0.0.3", 3, at(base, 11_000)),
            "",
            "expired"
        );

        // A forged row for the real PC's address does not block connecting while the real row is live.
        list.seen(
            versioned("real", "R", "10.0.0.5", 5, PROTOCOL_VERSION),
            false,
            base,
        );
        list.seen(
            versioned("fake", "F", "10.0.0.5", 5, PROTOCOL_VERSION + 1),
            false,
            base,
        );
        assert_eq!(list.update_needed_at("10.0.0.5", 5, base), "");
    }

    /// AC-32 (HOSTILE-2): 40 forged ids from one source address keep at most 4 rows from that
    /// address, so a real PC from another address is still listed.
    #[test]
    fn one_source_address_is_capped_at_four_ids_so_a_real_pc_stays_listed() {
        let base = Instant::now();
        let mut list = HostList::new();
        for i in 0..40 {
            list.seen(
                beacon(&format!("fake-{i}"), "Fake", "10.9.9.9", 41721),
                false,
                base,
            );
        }
        let from_attacker = list.live(base).filter(|h| h.ip == "10.9.9.9").count();
        assert!(
            from_attacker <= 4,
            "one source address must keep at most 4 ids, got {from_attacker}"
        );
        list.seen(
            beacon("real-pc", "Desk", "10.0.0.2", 41721),
            false,
            at(base, 100),
        );
        assert!(
            names(&list, at(base, 100)).contains(&"Desk".to_owned()),
            "real PC from another address must still be listed"
        );
    }

    /// AC-41 (R2-2): four forged ids sent from the paired PC's own address, while its row is gone,
    /// never keep the PC itself out when it beacons again.
    #[test]
    fn four_spoofed_ids_from_the_paired_pcs_own_address_never_hide_it() {
        let base = Instant::now();
        let mut list = HostList::new();
        for i in 0..MAX_HOSTS_PER_IP {
            list.seen(
                beacon(&format!("fake-{i}"), "Fake", "10.0.0.2", 41721),
                false,
                base,
            );
        }
        list.seen(
            beacon("desk", "Desk", "10.0.0.2", 41721),
            true,
            at(base, 100),
        );
        let listed = names(&list, at(base, 100));
        assert!(
            listed.contains(&"Desk".to_owned()),
            "the paired PC is hidden: {listed:?}"
        );
        assert_eq!(
            list.live(at(base, 100))
                .filter(|h| h.device_name == "Fake")
                .count(),
            MAX_HOSTS_PER_IP,
            "the paired PC does not count against its address's cap"
        );
    }

    /// AC-41 (R2-2): 8 source addresses with 4 forged ids each fill the list. The paired PC is
    /// still listed and never evicted; an unpaired newcomer evicts the oldest unpaired row.
    #[test]
    fn a_full_list_keeps_the_paired_pc_and_evicts_the_oldest_unpaired_row() {
        let base = Instant::now();
        let mut list = HostList::new();
        list.seen(beacon("desk", "Desk", "10.0.0.2", 41721), true, base);
        for i in 0..MAX_HOSTS as u64 {
            let ip = format!("10.9.9.{}", i / MAX_HOSTS_PER_IP as u64 + 1);
            list.seen(
                beacon(&format!("fake-{i}"), "Fake", &ip, 1),
                false,
                at(base, i + 1),
            );
        }
        assert_eq!(list.live(at(base, 100)).count(), MAX_HOSTS + 1);

        list.seen(
            beacon("laptop", "Laptop", "10.0.0.3", 41721),
            false,
            at(base, 200),
        );
        let listed: Vec<String> = list
            .live(at(base, 200))
            .map(|h| h.device_id.clone())
            .collect();
        assert!(
            listed.contains(&"desk".to_owned()),
            "the paired PC was evicted"
        );
        assert!(
            listed.contains(&"laptop".to_owned()),
            "a full list refused a new PC"
        );
        assert!(
            !listed.contains(&"fake-0".to_owned()),
            "the oldest unpaired row stays"
        );
        assert_eq!(listed.len(), MAX_HOSTS + 1);

        // A fifth id from one address evicts that address's oldest row, not another address's.
        list.seen(
            beacon("fake-new", "Fake", "10.9.9.2", 1),
            false,
            at(base, 300),
        );
        let listed: Vec<String> = list
            .live(at(base, 300))
            .map(|h| h.device_id.clone())
            .collect();
        assert!(
            !listed.contains(&"fake-4".to_owned()),
            "10.9.9.2 holds five rows"
        );
        assert!(
            listed.contains(&"fake-1".to_owned()),
            "another address lost a row"
        );
        assert!(listed.contains(&"desk".to_owned()));
    }
}
