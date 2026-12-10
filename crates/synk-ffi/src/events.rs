//! Events pushed from the engine to Kotlin, delivered one at a time by `waitNextEventJson`.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};

use serde::Serialize;

use crate::engine::JOB_QUEUE;
use crate::lock;

/// Oldest events are dropped beyond this; the UI re-reads the snapshot on every wake-up anyway.
/// Room for one `TransferStatus` per queued transfer, which a teardown pushes all at once, plus
/// the other events around it.
const CAPACITY: usize = JOB_QUEUE + 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub enum Event {
    HostsChanged,
    Connected {
        host_name: String,
        host_ip: String,
    },
    Disconnected {
        reason: String,
        /// `user`, `timeout`, `rejected`, `replaced`, `peer_mismatch`, `host_closed` or `error`.
        code: &'static str,
    },
    PairingPrompt {
        host_name: String,
        sas_code: String,
        fingerprint_short: String,
    },
    PairingResolved,
    IncomingClipboardText {
        text: String,
        sensitive: bool,
    },
    IncomingClipboardImage {
        path: String,
    },
    TransferProgress {
        transfer_id: u64,
        file_name: String,
        sent_bytes: u64,
        total_bytes: u64,
    },
    TransferStatus {
        transfer_id: u64,
        file_name: String,
        ok: bool,
        reason: String,
    },
    LatencySample {
        rtt_us: u64,
    },
    Error {
        /// `handshake_rejected`, `peer_mismatch`, `pairing_required`, `not_connected`, `io`, `protocol`
        /// or `pairing_failed`.
        code: &'static str,
        message: String,
    },
}

struct State {
    items: VecDeque<Event>,
    closed: bool,
}

/// Blocking multi-producer queue with one consumer thread parked on a condvar.
pub struct EventQueue {
    state: Mutex<State>,
    ready: Condvar,
}

impl EventQueue {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                items: VecDeque::new(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Queue an event. A repeated `HostsChanged`, or a newer `LatencySample` or `TransferProgress`
    /// of the same transfer, replaces the one at the back instead of piling up.
    pub fn push(&self, event: Event) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        if let Some(last) = state.items.back_mut() {
            let superseded = match (&*last, &event) {
                (Event::HostsChanged, Event::HostsChanged)
                | (Event::LatencySample { .. }, Event::LatencySample { .. }) => true,
                (
                    Event::TransferProgress { transfer_id: a, .. },
                    Event::TransferProgress { transfer_id: b, .. },
                ) => a == b,
                _ => false,
            };
            if superseded {
                *last = event;
                return;
            }
        }
        if state.items.len() >= CAPACITY {
            state.items.pop_front();
        }
        state.items.push_back(event);
        drop(state);
        self.ready.notify_one();
    }

    /// Block until an event arrives. `None` once the queue is closed, immediately and for good.
    pub fn wait(&self) -> Option<Event> {
        let mut state = lock(&self.state);
        loop {
            if state.closed {
                return None;
            }
            if let Some(event) = state.items.pop_front() {
                return Some(event);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Wake every waiter with `None` and drop whatever is still queued.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.items.clear();
        drop(state);
        self.ready.notify_all();
    }
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use super::*;

    fn progress(id: u64, sent: u64) -> Event {
        Event::TransferProgress {
            transfer_id: id,
            file_name: "f".into(),
            sent_bytes: sent,
            total_bytes: 10,
        }
    }

    #[test]
    fn serializes_with_a_type_tag_and_no_payload_for_signals() {
        let json = |e: &Event| serde_json::to_string(e).unwrap();
        assert_eq!(json(&Event::HostsChanged), r#"{"type":"HostsChanged"}"#);
        assert_eq!(
            json(&Event::PairingResolved),
            r#"{"type":"PairingResolved"}"#
        );
        assert_eq!(
            json(&Event::Disconnected {
                reason: "gone".into(),
                code: "timeout"
            }),
            r#"{"type":"Disconnected","reason":"gone","code":"timeout"}"#
        );
    }

    #[test]
    fn repeats_are_coalesced_but_distinct_events_keep_their_order() {
        let q = EventQueue::new();
        q.push(Event::HostsChanged);
        q.push(Event::HostsChanged);
        q.push(progress(1, 1));
        q.push(progress(1, 2));
        q.push(progress(2, 1));
        q.push(Event::LatencySample { rtt_us: 5 });
        q.push(Event::LatencySample { rtt_us: 6 });
        assert_eq!(q.wait(), Some(Event::HostsChanged));
        assert_eq!(q.wait(), Some(progress(1, 2)));
        assert_eq!(q.wait(), Some(progress(2, 1)));
        assert_eq!(q.wait(), Some(Event::LatencySample { rtt_us: 6 }));
    }

    #[test]
    fn the_queue_is_bounded_and_drops_the_oldest() {
        let q = EventQueue::new();
        for i in 0..(CAPACITY as u64 + 10) {
            q.push(Event::IncomingClipboardImage {
                path: i.to_string(),
            });
        }
        assert_eq!(
            q.wait(),
            Some(Event::IncomingClipboardImage { path: "10".into() })
        );
    }

    #[test]
    fn a_teardown_of_a_full_transfer_queue_does_not_push_other_events_out() {
        let q = EventQueue::new();
        let error = Event::Error {
            code: "io",
            message: "x".into(),
        };
        q.push(error.clone());
        for id in 0..=JOB_QUEUE as u64 {
            q.push(Event::TransferStatus {
                transfer_id: id,
                file_name: "f".into(),
                ok: false,
                reason: "disconnected".into(),
            });
        }
        q.push(Event::Disconnected {
            reason: "gone".into(),
            code: "error",
        });
        assert_eq!(q.wait(), Some(error));
    }

    #[test]
    fn close_wakes_a_blocked_waiter_and_stays_closed() {
        let q = Arc::new(EventQueue::new());
        let waiter = {
            let q = Arc::clone(&q);
            std::thread::spawn(move || q.wait())
        };
        std::thread::sleep(Duration::from_millis(50));
        q.close();
        assert_eq!(waiter.join().unwrap(), None);
        q.push(Event::HostsChanged);
        assert_eq!(q.wait(), None);
    }
}
