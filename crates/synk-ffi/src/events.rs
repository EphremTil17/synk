//! Events pushed from the engine to Kotlin, delivered one at a time by `waitNextEventJson`.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, PoisonError};

use serde::{Serialize, Serializer};
use synk_core::transfer::TransferState;

use crate::lock;

/// Oldest events are dropped beyond this; the UI re-reads the snapshot on every wake-up anyway.
/// Room for the events of a folder of a thousand files arriving at once (an offer and a status
/// per file), and for the `TransferStatus` of every transfer a teardown fails all at once.
const CAPACITY: usize = 8192;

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
    /// The PC's file or directory offer was answered (accepted or refused; a refusal follows as
    /// `TransferStatus`). `path` is where it goes relative to the save root, `/`-separated. The
    /// group fields are empty or 0 for a single file.
    IncomingTransfer {
        #[serde(serialize_with = "kotlin_long")]
        transfer_id: u64,
        file_key: String,
        directory: bool,
        name: String,
        path: String,
        category: &'static str,
        size: u64,
        resumable_bytes: u64,
        group_key: String,
        group_folder: String,
        group_files: u64,
        group_bytes: u64,
    },
    /// At most four a second per transfer; `done` counts from byte 0, including a resumed prefix.
    TransferProgress {
        #[serde(serialize_with = "kotlin_long")]
        transfer_id: u64,
        /// The PC sends it to the phone.
        incoming: bool,
        file_name: String,
        done: u64,
        total: u64,
        bytes_per_sec: u64,
    },
    TransferStatus {
        #[serde(serialize_with = "kotlin_long")]
        transfer_id: u64,
        incoming: bool,
        file_name: String,
        /// `active`, `paused`, `done`, `failed` or `cancelled`.
        state: &'static str,
        /// Why it failed; empty otherwise.
        reason: String,
        /// The PC caused it (its stop, refusal or verdict).
        by_peer: bool,
        /// Where a received file was saved; empty otherwise.
        uri: String,
    },
    /// The PC asks this phone, its sender, to `resume`, `retry` or `cancel` the file `key` (or the
    /// folder `key` when `whole_group`). Answer by sending it again, ending the job, or
    /// `unavailable`.
    TransferAsked {
        key: String,
        whole_group: bool,
        action: &'static str,
    },
    /// The PC could not do what this phone asked of it (`Engine::ask`), and says why.
    TransferUnavailable {
        key: String,
        whole_group: bool,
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

/// A transfer id as Kotlin holds it: the same 64 bits in a `Long`, so every id round-trips through
/// `optLong` and back through JNI (`jni_bridge::id_from_kotlin`). The PC picks ids anywhere in
/// `u64`, and a JSON number above `Long.MAX_VALUE` would reach Kotlin as a `Double` that `optLong`
/// turns into `Long.MAX_VALUE`, the same for every such transfer.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `serialize_with` passes the field by reference"
)]
fn kotlin_long<S: Serializer>(id: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_i64(id.cast_signed())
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
                    Event::TransferProgress {
                        transfer_id: a,
                        incoming: x,
                        ..
                    },
                    Event::TransferProgress {
                        transfer_id: b,
                        incoming: y,
                        ..
                    },
                ) => a == b && x == y,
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

/// `state` as the word Kotlin reads, and the reason of a failure.
pub(crate) fn status_of(state: &TransferState) -> (&'static str, String) {
    match state {
        TransferState::Active => ("active", String::new()),
        TransferState::Paused => ("paused", String::new()),
        TransferState::Done => ("done", String::new()),
        TransferState::Failed(reason) => ("failed", reason.clone()),
        TransferState::Cancelled => ("cancelled", String::new()),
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

    fn progress(id: u64, done: u64) -> Event {
        progress_of(id, false, done)
    }

    fn progress_of(id: u64, incoming: bool, done: u64) -> Event {
        Event::TransferProgress {
            transfer_id: id,
            incoming,
            file_name: "f".into(),
            done,
            total: 10,
            bytes_per_sec: 0,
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

    /// Device test of `bdf2b9a`: the PC picks its first transfer id anywhere in `u64`. An id above
    /// `Long.MAX_VALUE` reached Kotlin as a `Double`, which `optLong` turned into
    /// `Long.MAX_VALUE` for every such transfer, so the members of a folder overwrote one another
    /// in the transfer list and the folder never finished. Every id now reads as an exact,
    /// distinct `Long` (`as_i64` fails where Kotlin would have rounded) and maps back to itself.
    #[test]
    fn every_transfer_id_reaches_kotlin_as_an_exact_long() {
        let ids = [
            1,
            i64::MAX.cast_unsigned(),
            1 << 63,
            (1 << 63) + 1,
            u64::MAX,
        ];
        let longs: Vec<i64> = ids
            .iter()
            .map(|&id| {
                let json = serde_json::to_string(&progress_of(id, true, 1)).unwrap();
                let value: serde_json::Value = serde_json::from_str(&json).unwrap();
                value["transfer_id"].as_i64().expect("a Long")
            })
            .collect();
        let back: Vec<u64> = longs
            .iter()
            .map(|&long| crate::jni_bridge::id_from_kotlin(long))
            .collect();
        assert_eq!(back, ids);
    }

    #[test]
    fn repeats_are_coalesced_but_distinct_events_keep_their_order() {
        let q = EventQueue::new();
        q.push(Event::HostsChanged);
        q.push(Event::HostsChanged);
        q.push(progress(1, 1));
        q.push(progress(1, 2));
        q.push(progress(2, 1));
        q.push(progress_of(2, true, 3));
        q.push(Event::LatencySample { rtt_us: 5 });
        q.push(Event::LatencySample { rtt_us: 6 });
        assert_eq!(q.wait(), Some(Event::HostsChanged));
        assert_eq!(q.wait(), Some(progress(1, 2)));
        assert_eq!(q.wait(), Some(progress(2, 1)));
        assert_eq!(
            q.wait(),
            Some(progress_of(2, true, 3)),
            "the same id in the other direction is another transfer"
        );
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
        for id in 0..3000 {
            q.push(Event::TransferStatus {
                transfer_id: id,
                incoming: false,
                file_name: "f".into(),
                state: "failed",
                reason: "disconnected".into(),
                by_peer: false,
                uri: String::new(),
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
