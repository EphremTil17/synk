//! The one live phone session: who it is, how to reach it, and how to end it.

use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use synk_core::host_input::HostInputProcessor;
use synk_core::session::{BulkItem, HostNotifier, SessionClosed};
use synk_core::transfer::TransferSender;
use tokio::sync::{mpsc, watch, Notify};

use super::lock;
use super::transfers::{LaneControl, WorkItem};
use super::typing::Typist;

/// A session that has completed its handshake and is registered with the daemon.
pub(crate) struct ActiveSession {
    /// Identifies this session; a newer session always has a larger one.
    pub generation: u64,
    pub device_id: String,
    pub device_name: String,
    /// The phone's app version, from its Hello.
    pub app_version: String,
    pub ip: IpAddr,
    /// Local interface address carrying this session's TCP control socket (for per-session network
    /// category reporting).
    pub local_ip: Option<IpAddr>,
    pub peer_fp: [u8; 32],
    pub closed: SessionClosed,
    pub bulk: mpsc::Sender<BulkItem>,
    /// Sends this PC's transfers (files, folders and clipboard images) over `bulk`.
    pub transfers: TransferSender,
    /// The lane that receives the phone's files.
    pub files_lane: mpsc::Sender<WorkItem>,
    /// Stops and requests from this side for that lane.
    pub files_control: LaneControl,
    pub rtt_us: Arc<AtomicU64>,
    pub rtt_min_us: Arc<AtomicU64>,
    pub processor: Arc<Mutex<HostInputProcessor>>,
    /// Types the phone's keys through `processor`.
    pub typist: Typist,
    pub images: Arc<ImageOutbox>,
    /// `HostNotice` frames to the phone, on the interactive lane.
    pub notices: HostNotifier,
}

impl ActiveSession {
    /// Tell the phone whether Windows lets its input through (`input_block`, 0-4 as in
    /// `HostNotice`) and whether the admin helper is on. Repeats of what it was last told send
    /// nothing; never waits.
    pub(crate) fn notify_host(&self, input_block: u8, helper_on: bool) {
        self.notices.notify(input_block, helper_on);
    }
}

#[derive(Default)]
struct OutboxSlot {
    queued: Option<Vec<u8>>,
    /// The id of the outbound image transfer being sent or awaiting the phone's verdict (0 when none).
    in_flight: u64,
}

/// The newest clipboard image waiting to go out. While one image is being sent, a newer one
/// replaces whatever was queued behind it, so a burst of copies never builds a backlog.
pub(crate) struct ImageOutbox {
    slot: Mutex<OutboxSlot>,
    pub wake: Notify,
    /// The id of the outbound image transfer the phone last settled (answered, refused or cancelled)
    /// or that the host gave up on (0 before any).
    settled: watch::Sender<u64>,
    /// The id of the image transfer the sender last finished with (after any cancel it owed).
    ended: watch::Sender<u64>,
    /// The id of the image transfer the host last cancelled itself (0 before any).
    cancelled: AtomicU64,
}

impl Default for ImageOutbox {
    fn default() -> Self {
        Self {
            slot: Mutex::default(),
            wake: Notify::new(),
            settled: watch::channel(0).0,
            ended: watch::channel(0).0,
            cancelled: AtomicU64::new(0),
        }
    }
}

impl ImageOutbox {
    pub(crate) fn offer(&self, png: Vec<u8>) {
        lock(&self.slot).queued = Some(png);
        self.wake.notify_one();
    }

    /// Take the queued image, if any, and make it the one in flight under the id `new_id` returns.
    /// Settlements of any other id (such as the phone cancelling its own inbound transfer) are not
    /// about it.
    pub(crate) fn start_next(&self, new_id: impl FnOnce() -> u64) -> Option<(u64, Vec<u8>)> {
        let mut slot = lock(&self.slot);
        let png = slot.queued.take()?;
        let id = new_id();
        slot.in_flight = id;
        drop(slot);
        Some((id, png))
    }

    /// The sender is done with the image transfer in flight (and has written whatever it owed the
    /// wire, such as a cancel): nothing is in flight any more.
    pub(crate) fn end(&self) {
        let id = {
            let mut slot = lock(&self.slot);
            std::mem::take(&mut slot.in_flight)
        };
        if id != 0 {
            self.ended.send_replace(id);
        }
    }

    /// Completes once the sender has finished with transfer `id`.
    pub(crate) async fn ended(&self, id: u64) {
        let _ = self.ended.subscribe().wait_for(|&done| done == id).await;
    }

    /// Record that the phone settled transfer `id` (a result, either way, or a cancel), if it is
    /// the image in flight.
    pub(crate) fn settle(&self, id: u64) {
        if id != 0 && id == lock(&self.slot).in_flight {
            self.settled.send_replace(id);
        }
    }

    /// Completes once transfer `id` has been settled.
    pub(crate) async fn settled(&self, id: u64) {
        let _ = self.settled.subscribe().wait_for(|&done| done == id).await;
    }

    /// A newer clipboard item replaces the image: forget the queued one and tell the sender to give
    /// up on the one in flight. Returns its id; the sender then cancels it on the wire (nobody else
    /// writes the image's frames, so the cancel is always behind them) and `ended(id)` completes.
    pub(crate) fn supersede(&self) -> Option<u64> {
        let id = {
            let mut slot = lock(&self.slot);
            slot.queued = None;
            slot.in_flight
        };
        if id == 0 {
            return None;
        }
        self.cancelled.store(id, Ordering::SeqCst);
        self.settled.send_replace(id);
        Some(id)
    }

    /// True when the host itself cancelled transfer `id`, so the phone's answer to it is no news.
    pub(crate) fn was_cancelled(&self, id: u64) -> bool {
        id != 0 && self.cancelled.load(Ordering::SeqCst) == id
    }
}

#[derive(Default)]
pub(crate) struct SessionRegistry {
    current: Mutex<Option<Arc<ActiveSession>>>,
}

/// Why `SessionRegistry::admit` turned a session away.
pub(crate) enum Refusal {
    /// The caller's check failed: the peer was removed while its handshake was in flight.
    Removed,
    /// Another phone owns the PC and the new connection was not user-initiated: its name.
    Busy(String),
}

/// The registry, locked for one admitted session: no other session registers until `install`.
pub(crate) struct Admission<'a>(MutexGuard<'a, Option<Arc<ActiveSession>>>);

impl Admission<'_> {
    /// Make `session` the current one unless a newer session (higher generation) already is.
    /// Returns the session that lost its place, which the caller must close: the one replaced, or
    /// `session` itself when a newer one registered first.
    pub(crate) fn install(mut self, session: Arc<ActiveSession>) -> Option<Arc<ActiveSession>> {
        if self
            .0
            .as_ref()
            .is_some_and(|existing| existing.generation > session.generation)
        {
            return Some(session);
        }
        self.0.replace(session)
    }
}

impl SessionRegistry {
    /// Lock the registry for a session of the device `peer_fp`, unless `allow` returns false (the
    /// peer was removed during its handshake) or another phone is live and `allow_replace_other`
    /// is false. The caller builds the session and installs it while it holds the admission, so
    /// the checks and the registration are one step and a refused phone is answered before its
    /// session (and its first `Ping`) exists.
    pub(crate) fn admit(
        &self,
        peer_fp: &[u8; 32],
        allow_replace_other: bool,
        allow: impl FnOnce() -> bool,
    ) -> Result<Admission<'_>, Refusal> {
        let current = lock(&self.current);
        if !allow() {
            return Err(Refusal::Removed);
        }
        if !allow_replace_other {
            if let Some(existing) = current.as_ref().filter(|e| e.peer_fp != *peer_fp) {
                return Err(Refusal::Busy(existing.device_name.clone()));
            }
        }
        Ok(Admission(current))
    }

    /// Make `session` the current one unless a newer session (higher generation) already is.
    /// Returns the session that lost its place, which the caller must close: the one replaced, or
    /// `session` itself when a newer one registered first.
    #[cfg(test)]
    pub(crate) fn register(&self, session: Arc<ActiveSession>) -> Option<Arc<ActiveSession>> {
        let admission = self.admit(&session.peer_fp, true, || true).ok()?;
        admission.install(session)
    }

    /// Forget session `generation` if it is still the current one; true when it was.
    pub(crate) fn unregister(&self, generation: u64) -> bool {
        let mut current = lock(&self.current);
        if current.as_ref().is_some_and(|s| s.generation == generation) {
            *current = None;
            true
        } else {
            false
        }
    }

    pub(crate) fn current(&self) -> Option<Arc<ActiveSession>> {
        lock(&self.current).clone()
    }

    pub(crate) fn is_active(&self) -> bool {
        lock(&self.current).is_some()
    }

    /// End the current session when it belongs to the device with certificate `fingerprint`, in an
    /// orderly way: the device is told, and does not retry on a timer. It tries again once it hears
    /// this PC, is refused as no longer paired, and stops.
    pub(crate) fn close_peer(&self, fingerprint: &[u8; 32]) {
        if let Some(session) = self.current().filter(|s| s.peer_fp == *fingerprint) {
            session.closed.close_orderly();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use synk_core::crypto::random_bytes;
    use synk_core::host_input::InputSink;
    use synk_core::protocol::ControlFrame;
    use synk_core::session::{Session, SessionHandles};
    use synk_core::transport::{FrameReader, FrameWriter};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

    use super::super::input::InputHub;
    use super::super::typing::SystemClock;
    use super::*;

    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    /// Accepts and drops every batch: these tests must never reach the real `SendInput`.
    struct NoSink;

    impl InputSink for NoSink {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            u32::try_from(inputs.len()).unwrap()
        }
    }

    /// A registered-session stand-in for `generation`, over an in-memory stream.
    fn session(
        generation: u64,
        processor: Arc<Mutex<HostInputProcessor>>,
    ) -> (Arc<ActiveSession>, tokio::io::DuplexStream) {
        let (ours, theirs) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(ours);
        let SessionHandles {
            hi,
            bulk,
            rtt_us,
            rtt_min_us,
            closed,
            ..
        } = Session::start(FrameReader::new(reader), FrameWriter::new(writer));
        let session = Arc::new(ActiveSession {
            generation,
            device_id: "phone".into(),
            device_name: "Phone".into(),
            app_version: "0.5.0".into(),
            ip: LOCALHOST,
            local_ip: Some(LOCALHOST),
            peer_fp: [0; 32],
            closed,
            transfers: TransferSender::start(bulk.clone(), Arc::new(|_| {})),
            files_lane: mpsc::channel(1).0,
            files_control: LaneControl::new(mpsc::channel(1).0).0,
            bulk,
            rtt_us,
            rtt_min_us,
            typist: Typist::start(
                Arc::clone(&processor),
                Arc::new(InputHub::new(true, 1.0)),
                Arc::new(SystemClock),
            ),
            processor,
            images: Arc::default(),
            notices: HostNotifier::new(hi),
        });
        (session, theirs)
    }

    #[tokio::test]
    async fn notify_host_sends_one_host_notice_per_change() {
        let processor = Arc::new(Mutex::new(HostInputProcessor::new(Box::new(NoSink))));
        let (session, theirs) = session(1, processor);
        session.notify_host(0, false);
        session.notify_host(1, false);
        session.notify_host(1, false);
        session.notify_host(3, false);
        let mut reader = FrameReader::new(theirs);
        let mut notices = Vec::new();
        while notices.len() < 2 {
            let frame = tokio::time::timeout(std::time::Duration::from_secs(5), reader.recv())
                .await
                .unwrap()
                .unwrap();
            if let ControlFrame::HostNotice { input_block, .. } = frame {
                notices.push(input_block);
            }
        }
        assert_eq!(notices, [1, 3]);
        session.notify_host(3, false);
        session.closed.close();
        while let Ok(Ok(frame)) =
            tokio::time::timeout(std::time::Duration::from_secs(5), reader.recv()).await
        {
            assert!(
                !matches!(frame, ControlFrame::HostNotice { .. }),
                "a repeat was sent"
            );
        }
    }

    #[tokio::test]
    async fn when_two_handshakes_finish_together_the_newer_session_keeps_everything() {
        let hub = InputHub::new(true, 1.0);
        let registry = SessionRegistry::default();
        let processor = || Arc::new(Mutex::new(HostInputProcessor::new(Box::new(NoSink))));
        let (key_a, key_b) = (random_bytes::<32>(), random_bytes::<32>());

        // A publishes (generation 1), B publishes (generation 2), B registers, then A registers.
        let (pa, pb) = (processor(), processor());
        let a = hub.publish(LOCALHOST, &key_a, Arc::clone(&pa));
        let b = hub.publish(LOCALHOST, &key_b, Arc::clone(&pb));
        assert!(b > a);
        let (session_a, _keep_a) = session(a, pa);
        let (session_b, _keep_b) = session(b, pb);
        assert!(registry.register(Arc::clone(&session_b)).is_none());
        let loser = registry
            .register(Arc::clone(&session_a))
            .expect("A is turned away");
        assert_eq!(loser.generation, a);
        loser.closed.close();

        assert_eq!(registry.current().unwrap().generation, b);
        // A's teardown must leave B's published opener alone.
        hub.unpublish(a);
        assert!(hub.is_published());
        assert!(!registry.unregister(a));
        assert_eq!(registry.current().unwrap().generation, b);
    }

    #[tokio::test]
    async fn a_newer_session_replaces_an_older_one_and_returns_it() {
        let registry = SessionRegistry::default();
        let processor = || Arc::new(Mutex::new(HostInputProcessor::new(Box::new(NoSink))));
        let (old, _keep_old) = session(1, processor());
        let (new, _keep_new) = session(2, processor());
        assert!(registry.register(old).is_none());
        let replaced = registry.register(new).expect("the old session is returned");
        assert_eq!(replaced.generation, 1);
        assert_eq!(registry.current().unwrap().generation, 2);
    }

    #[tokio::test]
    async fn only_the_settlement_of_the_image_being_sent_counts() {
        let outbox = ImageOutbox::default();
        outbox.offer(vec![1]);
        outbox.start_next(|| 7).expect("an image is queued");
        // The phone refuses image 7, then cancels its own transfer 9 before anyone looks.
        outbox.settle(7);
        outbox.settle(9);
        tokio::time::timeout(std::time::Duration::from_secs(1), outbox.settled(7))
            .await
            .expect("the settlement of 7 is not overwritten by 9");

        // A cancel for an id that is not in flight never aborts anything.
        let idle = ImageOutbox::default();
        idle.offer(vec![1]);
        idle.start_next(|| 7).expect("an image is queued");
        idle.settle(9);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), idle.settled(9))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_newer_clipboard_item_supersedes_the_queued_and_the_in_flight_image() {
        let outbox = ImageOutbox::default();
        assert_eq!(outbox.supersede(), None, "nothing to cancel while idle");

        outbox.offer(vec![1]);
        let (id, _) = outbox.start_next(|| 5).unwrap();
        outbox.offer(vec![2]);
        assert_eq!(outbox.supersede(), Some(id));
        assert!(
            outbox.start_next(|| 6).is_none(),
            "the queued image is gone"
        );
        assert!(outbox.was_cancelled(id) && !outbox.was_cancelled(id + 1));
        tokio::time::timeout(std::time::Duration::from_secs(1), outbox.settled(id))
            .await
            .expect("the sender is told to stop");

        outbox.end();
        assert_eq!(
            outbox.supersede(),
            None,
            "an ended transfer is not cancelled"
        );
    }
}
