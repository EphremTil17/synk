//! Pairing coordination: the time-limited "pairing mode" switch and the single pending SAS prompt.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use synk_core::session::PairingPrompt;
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use super::{lock, DaemonState, Notice};

/// How long pairing mode stays open after the user turns it on.
pub(crate) const PAIRING_MODE_WINDOW: Duration = Duration::from_secs(120);

/// How long a SAS prompt waits for the user. Matches the handshake's own prompt timeout.
pub(crate) const PROMPT_WINDOW: Duration = Duration::from_secs(60);

/// The device name is shown verbatim in the approval dialog, so only a bounded prefix is kept.
const MAX_SHOWN_NAME_CHARS: usize = 64;

/// A pairing request awaiting the user's decision, as shown in the UI.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PendingPairingView {
    pub request_id: u64,
    /// The handshake does not hand the prompt a device id; the certificate fingerprint prefix
    /// identifies the request instead.
    pub device_id: String,
    pub device_name: String,
    pub sas_code: String,
    pub fingerprint_short: String,
    pub expires_in_secs: u32,
}

struct Pending {
    request_id: u64,
    device_name: String,
    sas_code: String,
    fingerprint_short: String,
    expires: Instant,
    responder: oneshot::Sender<bool>,
}

pub(crate) struct Pairing {
    mode_window: Duration,
    prompt_window: Duration,
    mode_until: Mutex<Option<Instant>>,
    pending: Mutex<Option<Pending>>,
    next_request_id: AtomicU64,
    /// Whether an untrusted device is in a handshake right now.
    attempt_running: AtomicBool,
}

/// The right to run a handshake with an untrusted device; ends when dropped.
pub(crate) struct PairingAttempt<'a> {
    pairing: &'a Pairing,
}

impl Drop for PairingAttempt<'_> {
    fn drop(&mut self) {
        self.pairing.attempt_running.store(false, Ordering::Release);
    }
}

impl Pairing {
    pub(crate) const fn new(mode_window: Duration, prompt_window: Duration) -> Self {
        Self {
            mode_window,
            prompt_window,
            mode_until: Mutex::new(None),
            pending: Mutex::new(None),
            next_request_id: AtomicU64::new(1),
            attempt_running: AtomicBool::new(false),
        }
    }

    /// Claim the one handshake an untrusted device may run at a time. A stalling one holds it at
    /// most the handshake's pre-prompt bound.
    pub(crate) fn try_begin_attempt(&self) -> Option<PairingAttempt<'_>> {
        self.attempt_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| PairingAttempt { pairing: self })
    }

    pub(crate) fn open_mode(&self) {
        *lock(&self.mode_until) = Some(Instant::now() + self.mode_window);
    }

    pub(crate) fn close_mode(&self) {
        *lock(&self.mode_until) = None;
    }

    /// True while pairing mode is open; an expired window closes itself here.
    pub(crate) fn mode_open(&self) -> bool {
        let mut until = lock(&self.mode_until);
        match *until {
            Some(at) if at > Instant::now() => true,
            Some(_) => {
                *until = None;
                false
            }
            None => false,
        }
    }

    /// Whole seconds (rounded up) until pairing mode closes; `None` when it is closed.
    pub(crate) fn mode_remaining_secs(&self) -> Option<u32> {
        let until = (*lock(&self.mode_until))?;
        let left = until.checked_duration_since(Instant::now())?;
        Some(secs_ceil(left))
    }

    /// Claim the single pending slot. `None` when another request is still waiting: a second
    /// concurrent pairing is refused, never allowed to overwrite the first.
    fn begin(
        &self,
        device_name: &str,
        sas_code: &str,
        fingerprint_short: &str,
    ) -> Option<(u64, oneshot::Receiver<bool>)> {
        let mut slot = lock(&self.pending);
        if slot.as_ref().is_some_and(|p| p.expires > Instant::now()) {
            return None;
        }
        let request_id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
        let (responder, decision) = oneshot::channel();
        *slot = Some(Pending {
            request_id,
            device_name: device_name.chars().take(MAX_SHOWN_NAME_CHARS).collect(),
            sas_code: sas_code.to_owned(),
            fingerprint_short: fingerprint_short.to_owned(),
            expires: Instant::now() + self.prompt_window,
            responder,
        });
        drop(slot);
        Some((request_id, decision))
    }

    /// Deliver the user's decision. Does nothing, and returns false, unless `request_id` is the
    /// request that is pending right now.
    pub(crate) fn respond(&self, request_id: u64, approve: bool) -> bool {
        let mut slot = lock(&self.pending);
        if slot.as_ref().map(|p| p.request_id) != Some(request_id) {
            return false;
        }
        slot.take()
            .is_some_and(|pending| pending.responder.send(approve).is_ok())
    }

    /// Turn down the request on screen, if any: the handshake waiting for it ends as rejected.
    pub(crate) fn cancel_pending(&self) {
        let pending = lock(&self.pending).take();
        if let Some(pending) = pending {
            let _ = pending.responder.send(false);
        }
    }

    fn clear(&self, request_id: u64) {
        let mut slot = lock(&self.pending);
        if slot.as_ref().map(|p| p.request_id) == Some(request_id) {
            *slot = None;
        }
    }

    pub(crate) fn pending_view(&self) -> Option<PendingPairingView> {
        let slot = lock(&self.pending);
        let p = slot.as_ref()?;
        let left = p.expires.checked_duration_since(Instant::now())?;
        let view = PendingPairingView {
            request_id: p.request_id,
            device_id: p.fingerprint_short.clone(),
            device_name: p.device_name.clone(),
            sas_code: p.sas_code.clone(),
            fingerprint_short: p.fingerprint_short.clone(),
            expires_in_secs: secs_ceil(left),
        };
        drop(slot);
        Some(view)
    }
}

fn secs_ceil(d: Duration) -> u32 {
    u32::try_from(d.as_millis().div_ceil(1000)).unwrap_or(u32::MAX)
}

/// The SAS prompt of the handshake, answered through the UI's `respond_pairing`.
pub(crate) struct HostPrompt {
    pub state: Arc<DaemonState>,
}

impl PairingPrompt for HostPrompt {
    fn confirm(
        &self,
        peer_name: &str,
        code: &str,
        fingerprint_short: &str,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + '_>> {
        let state = Arc::clone(&self.state);
        let (name, code, short) = (
            peer_name.to_owned(),
            code.to_owned(),
            fingerprint_short.to_owned(),
        );
        Box::pin(async move {
            let Some((request_id, decision)) = state.pairing.begin(&name, &code, &short) else {
                if state.notice_due(Notice::PairingBusy) {
                    warn!(device = %name, "pairing request refused: another one is waiting for the user");
                } else {
                    debug!(device = %name, "pairing request refused: another one is waiting for the user");
                }
                return false;
            };
            // Whatever ends this future (decision, remote side deciding, timeout, session end)
            // clears the slot and closes the dialog.
            let _slot = ClearOnDrop {
                state: &state,
                request_id,
            };
            info!(device = %name, "pairing request waiting for the user");
            state.show_main_window();
            state.notify_ui();
            decision.await.unwrap_or(false)
        })
    }
}

struct ClearOnDrop<'a> {
    state: &'a DaemonState,
    request_id: u64,
}

impl Drop for ClearOnDrop<'_> {
    fn drop(&mut self) {
        self.state.pairing.clear(self.request_id);
        self.state.notify_ui();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairing() -> Pairing {
        Pairing::new(Duration::from_millis(80), Duration::from_secs(60))
    }

    #[test]
    fn pairing_mode_expires_by_itself() {
        let p = pairing();
        assert!(!p.mode_open());
        p.open_mode();
        assert!(p.mode_open());
        assert!(p.mode_remaining_secs().is_some());
        std::thread::sleep(Duration::from_millis(120));
        assert!(!p.mode_open());
        assert_eq!(p.mode_remaining_secs(), None);
    }

    #[test]
    fn closing_pairing_mode_takes_effect_at_once() {
        let p = pairing();
        p.open_mode();
        p.close_mode();
        assert!(!p.mode_open());
    }

    #[test]
    fn a_second_concurrent_request_is_refused_and_does_not_overwrite_the_first() {
        let p = pairing();
        let (first, mut decision) = p.begin("Pixel", "111111", "aabbcc").unwrap();
        assert!(p.begin("Intruder", "222222", "ddeeff").is_none());

        let view = p.pending_view().unwrap();
        assert_eq!(view.request_id, first);
        assert_eq!(view.device_name, "Pixel");
        assert_eq!(view.sas_code, "111111");
        assert!(view.expires_in_secs <= 60 && view.expires_in_secs > 0);

        assert!(p.respond(first, true));
        assert_eq!(decision.try_recv(), Ok(true));
        assert!(p.pending_view().is_none());
        assert!(p.begin("Next", "333333", "112233").is_some());
    }

    #[test]
    fn a_stale_request_id_does_nothing() {
        let p = pairing();
        let (id, mut decision) = p.begin("Pixel", "111111", "aabbcc").unwrap();
        assert!(!p.respond(id + 1, true));
        assert!(!p.respond(0, true));
        assert!(decision.try_recv().is_err());
        assert!(p.pending_view().is_some());

        p.clear(id);
        assert!(!p.respond(id, true));
        assert!(p.pending_view().is_none());
    }

    #[test]
    fn an_expired_request_frees_the_slot() {
        let p = Pairing::new(Duration::from_secs(1), Duration::from_millis(30));
        let (stale, _decision) = p.begin("Pixel", "111111", "aabbcc").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        assert!(p.pending_view().is_none());
        let (fresh, _decision) = p.begin("Pixel", "444444", "aabbcc").unwrap();
        assert_ne!(stale, fresh);
        assert!(!p.respond(stale, true));
    }

    #[test]
    fn only_one_untrusted_handshake_runs_at_a_time() {
        let p = pairing();
        let first = p.try_begin_attempt().expect("the first attempt");
        assert!(p.try_begin_attempt().is_none());
        assert!(
            p.try_begin_attempt().is_none(),
            "a refused try_begin_attempt must not release the running attempt's slot"
        );
        drop(first);
        assert!(p.try_begin_attempt().is_some());
    }

    #[test]
    fn cancelling_turns_the_pending_request_down_and_frees_the_slot() {
        let p = pairing();
        let (id, mut decision) = p.begin("Pixel", "111111", "aabbcc").unwrap();
        p.cancel_pending();
        assert_eq!(decision.try_recv(), Ok(false));
        assert!(p.pending_view().is_none());
        assert!(!p.respond(id, true));
        p.cancel_pending();
    }

    #[test]
    fn shown_names_are_bounded() {
        let p = pairing();
        p.begin(&"x".repeat(4000), "111111", "aabbcc").unwrap();
        assert_eq!(p.pending_view().unwrap().device_name.chars().count(), 64);
    }
}
