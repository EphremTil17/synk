//! The UDP input path: one dedicated high-priority thread, one socket for the daemon's lifetime.
//!
//! The thread reads datagrams, drops those from any source other than the current session's peer
//! before any cryptography, and injects each burst of queued datagrams in a single `SendInput`
//! call. The only things shared with the rest of the daemon are atomics (settings, counters, the
//! session generation) and a mutex that is taken when a session starts or ends and once per burst.

use std::ffi::c_void;
use std::io::{self, ErrorKind};
use std::mem::size_of;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use synk_core::crypto::UdpOpener;
use synk_core::host_input::{
    pointer_compensation, windows_pointer_multiplier, HostInputProcessor, DEFAULT_POINTER_SPEED,
};
use synk_core::transport::UdpInputReceiver;
use tracing::{debug, info, warn};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation,
    SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_HIGHEST,
};

use windows_sys::Win32::UI::WindowsAndMessaging::{
    SystemParametersInfoW, SPI_GETMOUSE, SPI_GETMOUSESPEED,
};

use super::lock;

/// How long the thread blocks in `recv` while idle before it looks at the stop flag and the
/// session generation.
const RECV_TIMEOUT: Duration = Duration::from_millis(250);

/// Shorter `recv` timeout used while a pinch is active, so its Ctrl hold ends within 100 ms of
/// `PINCH_CTRL_HOLD` when the final clear packet is lost, and while a release Windows refused is
/// owed, so it is tried again that often.
const PINCH_RECV_TIMEOUT: Duration = Duration::from_millis(100);

/// How often the input thread rereads the Windows pointer settings while a session runs.
const POINTER_SETTINGS_INTERVAL: Duration = Duration::from_secs(1);

/// Datagrams taken from the socket queue after the one that woke the thread, per burst. Bounds how
/// long one burst can hold the thread before it injects.
const MAX_BURST: usize = 64;

/// Maximum ended session processors kept waiting to retry refused teardown releases.
const MAX_OWED_PROCESSORS: usize = 8;

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const THREAD_STATE_SIZE: u32 = size_of::<THREAD_POWER_THROTTLING_STATE>() as u32;

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const PROCESS_STATE_SIZE: u32 = size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32;

/// Settings, counters and the current session, shared between the input thread and the daemon.
pub(crate) struct InputHub {
    enabled: AtomicBool,
    sensitivity_bits: AtomicU32,
    next_generation: AtomicU64,
    generation: AtomicU64,
    /// The newest generation ever published; read and written only under `slot`. `generation`
    /// cannot serve here, because `unpublish` moves it past reservations still waiting to publish.
    published: AtomicU64,
    /// The UDP port the input socket is bound to; 0 while it is not bound.
    port: AtomicU16,
    slot: Mutex<Option<Active>>,
    /// Ended session processors whose `release_all` was refused and must be retried by the input thread.
    owed: Mutex<Vec<Arc<Mutex<HostInputProcessor>>>>,
    /// Fast lock-free flag telling the input thread whether `owed` has entries to adopt.
    has_owed: AtomicBool,
    packets: AtomicU64,
    lost: AtomicU64,
    /// Datagrams dropped before they reached a session: oversized, from another source, or failing
    /// the length, replay or tag check.
    rejected: AtomicU64,
    /// Milliseconds after `epoch` of the last accepted packet, plus one; 0 means none yet.
    last_packet_ms: AtomicU64,
    /// Same, for the last key event.
    last_key_ms: AtomicU64,
    stop: AtomicBool,
    epoch: Instant,
}

struct Active {
    opener: UdpOpener,
    peer_ip: IpAddr,
    processor: Arc<Mutex<HostInputProcessor>>,
}

impl InputHub {
    pub(crate) fn new(enabled: bool, sensitivity: f32) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            sensitivity_bits: AtomicU32::new(sensitivity.to_bits()),
            next_generation: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            published: AtomicU64::new(0),
            port: AtomicU16::new(0),
            slot: Mutex::new(None),
            owed: Mutex::new(Vec::new()),
            has_owed: AtomicBool::new(false),
            packets: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            last_packet_ms: AtomicU64::new(0),
            last_key_ms: AtomicU64::new(0),
            stop: AtomicBool::new(false),
            epoch: Instant::now(),
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    pub(crate) fn set_sensitivity(&self, sensitivity: f32) {
        self.sensitivity_bits
            .store(sensitivity.to_bits(), Ordering::Relaxed);
    }

    fn sensitivity(&self) -> f32 {
        f32::from_bits(self.sensitivity_bits.load(Ordering::Relaxed))
    }

    /// The UDP port the input socket is bound to, or 0 when it could not be bound.
    pub(crate) fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    pub(crate) fn set_port(&self, port: u16) {
        self.port.store(port, Ordering::Relaxed);
    }

    pub(crate) fn packets(&self) -> u64 {
        self.packets.load(Ordering::Relaxed)
    }

    /// Datagrams missing from the sequence so far (gaps, minus those that arrived late).
    pub(crate) fn lost(&self) -> u64 {
        self.lost.load(Ordering::Relaxed)
    }

    /// Datagrams dropped before they reached a session, since the daemon started.
    pub(crate) fn rejected(&self) -> u64 {
        self.rejected.load(Ordering::Relaxed)
    }

    /// Time since the last accepted packet; `None` before the first one of this session.
    pub(crate) fn since_last_packet(&self) -> Option<Duration> {
        self.since(&self.last_packet_ms)
    }

    /// Note that a key event arrived.
    pub(crate) fn note_key(&self) {
        self.last_key_ms.store(self.now_stamp(), Ordering::Relaxed);
    }

    /// Time since the last packet or key event, whichever is newer; `None` before the first one of
    /// this session.
    pub(crate) fn since_last_input(&self) -> Option<Duration> {
        match (self.since_last_packet(), self.since(&self.last_key_ms)) {
            (Some(packet), Some(key)) => Some(packet.min(key)),
            (packet, key) => packet.or(key),
        }
    }

    fn since(&self, stamp: &AtomicU64) -> Option<Duration> {
        let stamp = stamp.load(Ordering::Relaxed).checked_sub(1)?;
        Some(
            self.epoch
                .elapsed()
                .saturating_sub(Duration::from_millis(stamp)),
        )
    }

    /// Allocate a monotonically increasing session generation without publishing an input slot yet.
    pub(crate) fn reserve_generation(&self) -> u64 {
        self.next_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Publish an input slot for a previously reserved `generation`, unless a newer generation was
    /// already published. Returns true if this generation became active.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the generation store stays under the slot lock, so a reader never pairs a new slot with an old generation"
    )]
    pub(crate) fn publish_for(
        &self,
        generation: u64,
        peer_ip: IpAddr,
        udp_key: &[u8; 32],
        processor: Arc<Mutex<HostInputProcessor>>,
    ) -> bool {
        let mut slot = lock(&self.slot);
        if self.published.load(Ordering::Relaxed) >= generation {
            return false;
        }
        self.published.store(generation, Ordering::Relaxed);
        *slot = Some(Active {
            opener: UdpOpener::new(udp_key),
            peer_ip: peer_ip.to_canonical(),
            processor,
        });
        self.packets.store(0, Ordering::Relaxed);
        self.lost.store(0, Ordering::Relaxed);
        self.last_packet_ms.store(0, Ordering::Relaxed);
        self.last_key_ms.store(0, Ordering::Relaxed);
        self.generation.store(generation, Ordering::Release);
        true
    }

    /// Make a session current: from now on datagrams from `peer_ip` that open under `udp_key` are
    /// injected through `processor`. Replaces any previous session and returns the new generation.
    #[cfg(test)]
    pub(crate) fn publish(
        &self,
        peer_ip: IpAddr,
        udp_key: &[u8; 32],
        processor: Arc<Mutex<HostInputProcessor>>,
    ) -> u64 {
        let generation = self.reserve_generation();
        self.publish_for(generation, peer_ip, udp_key, processor);
        generation
    }

    #[cfg(test)]
    pub(super) fn is_published(&self) -> bool {
        lock(&self.slot).is_some()
    }

    /// End session `generation`. Does nothing when a newer session has replaced it.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the generation check and the clear must happen under one lock"
    )]
    pub(crate) fn unpublish(&self, generation: u64) {
        let mut slot = lock(&self.slot);
        if self.generation.load(Ordering::Acquire) == generation {
            *slot = None;
            let cleared = self.reserve_generation();
            self.generation.store(cleared, Ordering::Release);
        }
    }

    /// Hand an ended processor whose `release_all` was refused to the input thread so it keeps
    /// retrying until Windows accepts the releases.
    pub(crate) fn defer_owed(&self, processor: Arc<Mutex<HostInputProcessor>>) {
        let mut owed = lock(&self.owed);
        if owed
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &processor))
        {
            return;
        }
        if owed.len() >= MAX_OWED_PROCESSORS {
            owed.remove(0);
        }
        owed.push(processor);
        drop(owed);
        self.has_owed.store(true, Ordering::Release);
    }

    /// Ask the input thread to exit (it notices within `RECV_TIMEOUT`).
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "milliseconds since the hub started fit u64 for 584 million years"
    )]
    fn now_stamp(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64 + 1
    }
}

/// Which sequence numbers of one session have arrived, to keep the shared `lost` count honest.
#[derive(Default)]
struct SeqGaps {
    /// The first sequence number seen; 0 before any.
    first: u64,
    highest: u64,
}

impl SeqGaps {
    /// Account for an authenticated packet. Everything between the previous highest number and
    /// this one counts as lost (the sender starts at 1, so a first packet above 1 means the ones
    /// before it were lost). A packet below the highest is a late arrival of a counted loss, except
    /// those below the first one seen, which were never part of a counted gap.
    fn observe(&mut self, seq: u64, lost: &AtomicU64) {
        if self.first == 0 {
            self.first = seq;
        }
        if seq > self.highest {
            lost.fetch_add(seq - self.highest - 1, Ordering::Relaxed);
            self.highest = seq;
        } else if seq > self.first {
            // A republish can reset `lost` to 0 at any moment: never step below it.
            let _ = lost.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
        }
    }
}

/// The input thread's private view of the current session.
struct Local {
    opener: UdpOpener,
    peer_ip: IpAddr,
    processor: Arc<Mutex<HostInputProcessor>>,
    seqs: SeqGaps,
}

/// Reads the Windows pointer settings: `(slider position, "Enhance pointer precision" on)`. The
/// system one is `read_pointer_settings`; tests pass a fixed one, so none of them depends on the
/// machine's mouse settings.
pub(crate) type PointerSettings = fn() -> (i32, bool);

/// The pointer-speed slider and "Enhance pointer precision" flag as the interactive user has them.
/// A failed read counts as the untouched defaults.
pub(crate) fn read_pointer_settings() -> (i32, bool) {
    let mut speed = DEFAULT_POINTER_SPEED;
    // SAFETY: SPI_GETMOUSESPEED writes one i32 through the pointer, which is valid for it.
    let speed_ok = unsafe {
        SystemParametersInfoW(SPI_GETMOUSESPEED, 0, (&raw mut speed).cast::<c_void>(), 0)
    };
    if speed_ok == 0 {
        speed = DEFAULT_POINTER_SPEED;
    }
    let mut mouse = [0i32; 3];
    // SAFETY: SPI_GETMOUSE writes three i32 (two thresholds and the acceleration flag) through the pointer.
    let mouse_ok =
        unsafe { SystemParametersInfoW(SPI_GETMOUSE, 0, mouse.as_mut_ptr().cast::<c_void>(), 0) };
    (speed, mouse_ok != 0 && mouse[2] != 0)
}

/// Settings of a machine whose pointer was never touched (slider 10, no precision enhancement),
/// for tests that must not depend on the real ones.
#[cfg(test)]
pub(super) const fn untouched_settings() -> (i32, bool) {
    (DEFAULT_POINTER_SPEED, false)
}

/// The factor that cancels the Windows pointer-speed slider. It is read when a session starts and
/// again by the first burst after each `POINTER_SETTINGS_INTERVAL`, so a packet never makes a
/// system call of its own.
struct OsPointerScale {
    scale: f32,
    read_at: Instant,
    warned: bool,
}

impl OsPointerScale {
    fn new() -> Self {
        Self {
            scale: 1.0,
            read_at: Instant::now(),
            warned: false,
        }
    }

    fn due(&self) -> bool {
        self.read_at.elapsed() >= POINTER_SETTINGS_INTERVAL
    }

    /// Take a fresh reading. "Enhance pointer precision" cannot be undone, so it is warned about
    /// once per session and the scale stays 1.
    fn update(&mut self, (speed, enhance_precision): (i32, bool)) {
        self.read_at = Instant::now();
        self.scale = pointer_compensation(speed, enhance_precision);
        if enhance_precision && !self.warned {
            self.warned = true;
            warn!("Windows Enhance pointer precision is on; it stacks with Synk's pointer acceleration");
        }
    }

    fn begin_session(&mut self, settings: (i32, bool)) {
        self.warned = false;
        self.update(settings);
        let (speed, enhance_precision) = settings;
        if !enhance_precision && windows_pointer_multiplier(speed) > 1.0 {
            info!(
                speed,
                "Windows pointer speed is above 10: it multiplies every injected count, so moves land in coarser steps"
            );
        }
    }
}

struct Worker {
    hub: Arc<InputHub>,
    generation: u64,
    local: Option<Local>,
    owed: Vec<Arc<Mutex<HostInputProcessor>>>,
    os_scale: OsPointerScale,
    read_settings: PointerSettings,
}

impl Worker {
    fn new(hub: Arc<InputHub>, read_settings: PointerSettings) -> Self {
        Self {
            hub,
            generation: 0,
            local: None,
            owed: Vec::new(),
            os_scale: OsPointerScale::new(),
            read_settings,
        }
    }

    fn retain_owed(&mut self, processor: Arc<Mutex<HostInputProcessor>>) {
        if self
            .owed
            .iter()
            .any(|existing| Arc::ptr_eq(existing, &processor))
        {
            return;
        }
        if self.owed.len() >= MAX_OWED_PROCESSORS {
            self.owed.remove(0);
        }
        self.owed.push(processor);
    }

    fn drain_hub_owed(&mut self) {
        if !self.hub.has_owed.swap(false, Ordering::AcqRel) {
            return;
        }
        let incoming: Vec<_> = lock(&self.hub.owed).drain(..).collect();
        for proc in incoming {
            self.retain_owed(proc);
        }
    }

    fn flush_owed(&mut self, now: Instant) {
        self.drain_hub_owed();
        self.owed.retain(|proc| {
            let mut guard = lock(proc);
            guard.tick(now);
            guard.has_owed_releases()
        });
    }

    fn has_owed_releases(&self) -> bool {
        !self.owed.is_empty() || self.hub.has_owed.load(Ordering::Acquire)
    }

    /// Follow a generation change: release whatever the old session still holds down and adopt
    /// the new one.
    fn sync_generation(&mut self) {
        if self.hub.generation.load(Ordering::Acquire) == self.generation {
            return;
        }
        let adopted = {
            let mut slot = lock(&self.hub.slot);
            self.generation = self.hub.generation.load(Ordering::Acquire);
            slot.take()
        };
        if let Some(old) = self.local.take() {
            let still_owed = {
                let mut proc = lock(&old.processor);
                proc.release_all();
                proc.has_owed_releases()
            };
            if still_owed {
                self.retain_owed(old.processor);
            }
        }
        self.local = adopted.map(|a| Local {
            opener: a.opener,
            peer_ip: a.peer_ip,
            processor: a.processor,
            seqs: SeqGaps::default(),
        });
        if self.local.is_some() {
            self.os_scale.begin_session((self.read_settings)());
        }
    }

    /// Inject one burst: the datagram that was just received, then whatever `next` still yields.
    /// Every datagram is checked (source address, length, replay window, tag) before it is applied,
    /// and the whole burst reaches the sink in one call.
    fn burst(
        &mut self,
        buf: &mut [u8; 64],
        first: (usize, IpAddr),
        mut next: impl FnMut(&mut [u8; 64]) -> Option<(usize, IpAddr)>,
        now: Instant,
    ) {
        self.sync_generation();
        if self.has_owed_releases() {
            self.flush_owed(now);
        }
        let enabled = self.hub.enabled();
        let Some(local) = self.local.as_mut() else {
            return;
        };
        if self.os_scale.due() {
            self.os_scale.update((self.read_settings)());
        }
        let sensitivity = self.hub.sensitivity() * self.os_scale.scale;
        let mut processor = lock(&local.processor);

        let mut accepted = 0u64;
        let mut rejected = 0u64;
        let mut current = Some(first);
        let mut drained = 0;
        while let Some((len, from)) = current {
            if from.to_canonical() == local.peer_ip {
                if let Ok((seq, pkt)) = local.opener.open(&buf[..len]) {
                    accepted += 1;
                    local.seqs.observe(seq, &self.hub.lost);
                    processor.apply_at(seq, &pkt, sensitivity, enabled, now);
                } else {
                    rejected += 1;
                }
            } else {
                rejected += 1;
            }
            current = if drained < MAX_BURST {
                drained += 1;
                next(buf)
            } else {
                None
            };
        }
        processor.tick(now);
        processor.flush();
        drop(processor);
        if rejected > 0 {
            self.hub.rejected.fetch_add(rejected, Ordering::Relaxed);
        }
        if accepted > 0 {
            self.hub.packets.fetch_add(accepted, Ordering::Relaxed);
            self.hub
                .last_packet_ms
                .store(self.hub.now_stamp(), Ordering::Relaxed);
        }
    }

    /// True while the current session needs ticks: a pinch holds Ctrl, or Windows refused a
    /// release that is still owed.
    fn session_needs_tick(&self) -> bool {
        self.local.as_ref().is_some_and(|local| {
            let processor = lock(&local.processor);
            processor.has_active_pinch() || processor.has_owed_releases()
        })
    }

    /// Release a pinch's Ctrl whose hold ran out while no datagram came, and retry any owed
    /// releases, of this session or of ended ones.
    fn tick(&mut self, now: Instant) {
        if self.has_owed_releases() {
            self.flush_owed(now);
        }
        if let Some(local) = self.local.as_ref() {
            lock(&local.processor).tick(now);
        }
    }

    fn release_everything(&mut self) {
        if let Some(local) = self.local.take() {
            lock(&local.processor).release_all();
        }
        if self.has_owed_releases() {
            self.flush_owed(Instant::now());
        }
    }
}

/// Start the input thread on `receiver`, reading the Windows pointer settings with
/// `read_settings`. It runs until `hub.stop()`.
pub(crate) fn spawn_input_thread(
    receiver: UdpInputReceiver,
    hub: Arc<InputHub>,
    read_settings: PointerSettings,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("synk-input".to_string())
        .spawn(move || run(&receiver, &hub, read_settings))
}

/// The next datagram already queued on the socket, skipping oversized ones (which are counted as
/// rejected). At most `MAX_BURST` of them are skipped per burst, so junk cannot hold the burst
/// back from being injected.
fn next_queued<'a>(
    receiver: &'a UdpInputReceiver,
    hub: &'a InputHub,
) -> impl FnMut(&mut [u8; 64]) -> Option<(usize, IpAddr)> + 'a {
    let mut skipped = 0;
    move |buf| loop {
        match receiver.try_recv_raw(buf) {
            Ok((len, from)) => return Some((len, from.ip())),
            Err(err) if err.kind() == ErrorKind::InvalidData && skipped < MAX_BURST => {
                skipped += 1;
                hub.rejected.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => return None,
        }
    }
}

/// Raise this thread's priority and keep Windows from throttling it (`EcoQoS`) or the process it
/// belongs to for power saving. Each step that fails is logged once and skipped.
fn prefer_speed() {
    // SAFETY: plain call on the current thread's pseudo handle.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) } == 0 {
        warn!("could not raise the input thread priority");
    }

    let thread = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pointer and size describe a live THREAD_POWER_THROTTLING_STATE.
    let thread_ok = unsafe {
        SetThreadInformation(
            GetCurrentThread(),
            ThreadPowerThrottling,
            (&raw const thread).cast::<c_void>(),
            THREAD_STATE_SIZE,
        )
    };
    if thread_ok == 0 {
        warn!("could not opt the input thread out of power throttling");
    }

    let process = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };
    // SAFETY: the pointer and size describe a live PROCESS_POWER_THROTTLING_STATE.
    let process_ok = unsafe {
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const process).cast::<c_void>(),
            PROCESS_STATE_SIZE,
        )
    };
    if process_ok == 0 {
        warn!("could not opt the process out of power throttling");
    }
}

fn run(receiver: &UdpInputReceiver, hub: &Arc<InputHub>, read_settings: PointerSettings) {
    run_with_clock(receiver, hub, read_settings, Instant::now);
}

fn run_with_clock(
    receiver: &UdpInputReceiver,
    hub: &Arc<InputHub>,
    read_settings: PointerSettings,
    clock: impl Fn() -> Instant,
) {
    prefer_speed();
    let mut current_timeout = RECV_TIMEOUT;
    if let Err(err) = receiver.set_read_timeout(Some(current_timeout)) {
        warn!(error = %err, "could not set the input socket timeout");
    }

    let mut worker = Worker::new(Arc::clone(hub), read_settings);
    let mut buf = [0u8; 64];
    while !hub.stop.load(Ordering::Relaxed) {
        match receiver.recv_raw(&mut buf) {
            Ok((len, from)) => {
                worker.burst(
                    &mut buf,
                    (len, from.ip()),
                    next_queued(receiver, hub),
                    clock(),
                );
            }
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
            // The datagram is already gone: count it and read on, with no pause.
            Err(err) if err.kind() == ErrorKind::InvalidData => {
                hub.rejected.fetch_add(1, Ordering::Relaxed);
            }
            Err(err) => {
                debug!(error = %err, "UDP input receive error");
                thread::sleep(Duration::from_millis(10));
            }
        }
        worker.sync_generation();
        worker.tick(clock());
        let desired = if worker.session_needs_tick() || worker.has_owed_releases() {
            PINCH_RECV_TIMEOUT
        } else {
            RECV_TIMEOUT
        };
        if desired != current_timeout {
            match receiver.set_read_timeout(Some(desired)) {
                Ok(()) => current_timeout = desired,
                Err(err) => warn!(error = %err, "could not update the input socket timeout"),
            }
        }
    }
    worker.release_everything();
    debug!(rejected = hub.rejected(), "input thread stopped");
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
    use std::sync::atomic::AtomicUsize;

    use synk_core::host_input::{InputSink, PINCH_CTRL_HOLD};
    use synk_core::protocol::{InputState, MODIFIER_CTRL};
    use synk_core::transport::UdpInputSender;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, INPUT_MOUSE, KEYEVENTF_KEYUP, MOUSEEVENTF_LEFTDOWN,
        MOUSEEVENTF_LEFTUP, MOUSEEVENTF_WHEEL, VK_CONTROL,
    };

    use super::*;

    thread_local! {
        static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
    }

    /// Counts the allocations made by the current thread.
    struct CountingAllocator;

    // SAFETY: every call is forwarded unchanged to the system allocator.
    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
            unsafe {
                ALLOCATIONS.with(|n| n.set(n.get() + 1));
                System.alloc(layout)
            }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
            unsafe {
                System.dealloc(ptr, layout);
            }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            // SAFETY: the caller upholds the `GlobalAlloc` contract for this call and it is passed through as is.
            unsafe {
                ALLOCATIONS.with(|n| n.set(n.get() + 1));
                System.realloc(ptr, layout, new_size)
            }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    fn allocations() -> u64 {
        ALLOCATIONS.with(Cell::get)
    }

    /// Records the mouse button flags of every injected input and how many calls it took.
    #[derive(Clone, Default)]
    struct Probe {
        flags: Arc<Mutex<Vec<u32>>>,
        calls: Arc<AtomicUsize>,
    }

    impl InputSink for Probe {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut flags = self.flags.lock().unwrap();
            for input in inputs {
                // SAFETY: this test only injects mouse inputs.
                flags.push(unsafe { input.Anonymous.mi.dwFlags });
            }
            drop(flags);
            u32::try_from(inputs.len()).unwrap()
        }
    }

    /// Counts the inputs injected and the `inject` calls they arrived in.
    #[derive(Clone, Default)]
    struct Counter {
        inputs: Arc<AtomicUsize>,
        calls: Arc<AtomicUsize>,
    }

    impl InputSink for Counter {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            self.inputs.fetch_add(inputs.len(), Ordering::Relaxed);
            self.calls.fetch_add(1, Ordering::Relaxed);
            u32::try_from(inputs.len()).unwrap()
        }
    }

    const KEY: [u8; 32] = [7; 32];
    const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9));

    fn processor_with(sink: impl InputSink + 'static) -> Arc<Mutex<HostInputProcessor>> {
        Arc::new(Mutex::new(HostInputProcessor::new(Box::new(sink))))
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn pointer(dx: i16) -> InputState {
        InputState {
            dx,
            ..Default::default()
        }
    }

    fn sealed(count: usize, make: impl Fn(usize) -> InputState) -> Vec<[u8; 64]> {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender = UdpInputSender::connect(rx.local_addr().unwrap(), &KEY).unwrap();
        (0..count)
            .map(|i| {
                sender.send(&make(i)).unwrap();
                let mut wire = [0u8; 64];
                rx.recv_from(&mut wire).unwrap();
                wire
            })
            .collect()
    }

    /// Collects what tracing writes, to count log lines.
    #[derive(Clone, Default)]
    struct LogBuf(Arc<Mutex<Vec<u8>>>);

    impl io::Write for LogBuf {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn the_os_scale_cancels_the_slider_and_warns_once_per_session_about_precision() {
        let log = LogBuf::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            let mut os = OsPointerScale::new();
            os.begin_session((8, false));
            assert!((os.scale - 1.0 / 0.75).abs() < 1e-6);

            os.update((8, true));
            os.update((8, true));
            assert_eq!(os.scale, 1.0);
            os.update((14, false));
            assert_eq!(os.scale, 0.5);
            os.update((8, true));

            os.begin_session((20, true));
            assert_eq!(os.scale, 1.0);
        });
        let text = String::from_utf8(lock(&log.0).clone()).unwrap();
        assert_eq!(
            text.matches("Enhance pointer precision").count(),
            2,
            "{text}"
        );
    }

    #[test]
    #[ignore = "reads the real Windows pointer settings of the machine it runs on"]
    fn the_system_pointer_settings_are_readable() {
        let (speed, _) = read_pointer_settings();
        assert!((1..=20).contains(&speed));
    }

    #[test]
    fn datagrams_from_another_source_are_ignored_before_crypto() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = rx.local_addr().unwrap().port();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let probe = Probe::default();

        // The registered peer is 192.0.2.9, but the datagrams really come from 127.0.0.1.
        hub.publish(OTHER, &KEY, processor_with(probe.clone()));
        let thread = spawn_input_thread(rx, Arc::clone(&hub), untouched_settings).unwrap();
        let sender = UdpInputSender::connect(SocketAddr::new(LOCALHOST, port), &KEY).unwrap();
        for _ in 0..5 {
            sender
                .send(&InputState {
                    buttons: 1,
                    press: [1, 0, 0],
                    ..Default::default()
                })
                .unwrap();
        }
        thread::sleep(Duration::from_millis(400));
        assert_eq!(hub.packets(), 0);
        assert!(probe.flags.lock().unwrap().is_empty());

        // The same key and the right source address are accepted.
        hub.publish(LOCALHOST, &KEY, processor_with(probe.clone()));
        for _ in 0..3 {
            sender
                .send(&InputState {
                    buttons: 1,
                    press: [1, 0, 0],
                    ..Default::default()
                })
                .unwrap();
        }
        wait_for("accepted packets", || hub.packets() == 3);
        assert_eq!(*probe.flags.lock().unwrap(), [MOUSEEVENTF_LEFTDOWN]);

        hub.stop();
        thread.join().unwrap();
    }

    #[test]
    fn switching_generation_releases_the_held_buttons_of_the_old_session() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = rx.local_addr().unwrap().port();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let old = Probe::default();
        let new = Probe::default();

        hub.publish(LOCALHOST, &KEY, processor_with(old.clone()));
        let thread = spawn_input_thread(rx, Arc::clone(&hub), untouched_settings).unwrap();
        let sender = UdpInputSender::connect(SocketAddr::new(LOCALHOST, port), &KEY).unwrap();
        sender
            .send(&InputState {
                buttons: 1,
                press: [1, 0, 0],
                ..Default::default()
            })
            .unwrap();
        wait_for("the press", || hub.packets() == 1);
        assert_eq!(*old.flags.lock().unwrap(), [MOUSEEVENTF_LEFTDOWN]);

        // A newer session replaces the old one while its button is still held.
        hub.publish(LOCALHOST, &[9; 32], processor_with(new.clone()));
        wait_for("the release", || old.flags.lock().unwrap().len() == 2);
        assert_eq!(
            *old.flags.lock().unwrap(),
            [MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP]
        );
        assert!(new.flags.lock().unwrap().is_empty());

        // The old session's key no longer opens anything.
        sender.send(&pointer(8)).unwrap();
        thread::sleep(Duration::from_millis(300));
        assert_eq!(hub.packets(), 0);

        hub.stop();
        thread.join().unwrap();
    }

    #[test]
    fn unpublish_of_a_replaced_generation_leaves_the_new_session_alone() {
        let hub = InputHub::new(true, 1.0);
        let first = hub.publish(LOCALHOST, &KEY, processor_with(Probe::default()));
        let second = hub.publish(LOCALHOST, &KEY, processor_with(Probe::default()));
        hub.unpublish(first);
        assert!(lock(&hub.slot).is_some());
        hub.unpublish(second);
        assert!(lock(&hub.slot).is_none());
    }

    #[test]
    fn a_teardown_between_reserve_and_publish_never_refuses_the_new_session() {
        let hub = InputHub::new(true, 1.0);
        let a = hub.publish(LOCALHOST, &KEY, processor_with(Probe::default()));
        let b = hub.reserve_generation();
        hub.unpublish(a);
        assert!(
            hub.publish_for(b, LOCALHOST, &KEY, processor_with(Probe::default())),
            "the new session's input slot was refused"
        );
        assert!(hub.is_published());

        // An older reservation still never replaces a newer published session.
        let stale = hub.reserve_generation();
        let newer = hub.reserve_generation();
        assert!(hub.publish_for(newer, LOCALHOST, &KEY, processor_with(Probe::default())));
        hub.unpublish(newer);
        assert!(!hub.publish_for(stale, LOCALHOST, &KEY, processor_with(Probe::default())));
        assert!(!hub.is_published());
    }

    #[test]
    fn oversized_datagrams_are_counted_without_the_ten_millisecond_pause() {
        const JUNK: usize = 200;
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = rx.local_addr().unwrap();
        let hub = Arc::new(InputHub::new(true, 1.0));
        hub.publish(LOCALHOST, &KEY, processor_with(Probe::default()));
        let thread = spawn_input_thread(rx, Arc::clone(&hub), untouched_settings).unwrap();

        let valid = sealed(1, |_| pointer(8))[0];
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let started = Instant::now();
        for _ in 0..JUNK {
            socket.send_to(&[0xAA; 100], addr).unwrap();
        }
        socket.send_to(&valid[..38], addr).unwrap();
        wait_for("the valid packet", || hub.packets() == 1);

        // A pause per junk datagram would take at least JUNK * 10 ms = 2 s.
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the valid packet took {:?}",
            started.elapsed()
        );
        assert_eq!(hub.rejected(), JUNK as u64);

        hub.stop();
        thread.join().unwrap();
    }

    #[test]
    fn a_burst_drains_past_oversized_datagrams() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let addr = rx.local_addr().unwrap();
        let hub = InputHub::new(true, 1.0);
        let [first, second] = <[[u8; 64]; 2]>::try_from(sealed(2, |_| pointer(8))).unwrap();

        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.send_to(&first[..38], addr).unwrap();
        socket.send_to(&[0xAA; 100], addr).unwrap();
        socket.send_to(&second[..38], addr).unwrap();

        let mut buf = [0u8; 64];
        let (len, _) = rx.recv_raw(&mut buf).unwrap();
        assert_eq!(&buf[..len], &first[..38]);
        // The junk in the middle does not end the drain.
        let mut next = next_queued(&rx, &hub);
        let (len, from) = next(&mut buf).expect("the packet behind the junk");
        assert_eq!((&buf[..len], from), (&second[..38], LOCALHOST));
        assert_eq!(hub.rejected(), 1);
        assert!(next(&mut buf).is_none());
    }

    #[test]
    fn the_thread_exits_when_stopped() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let thread = spawn_input_thread(rx, Arc::clone(&hub), untouched_settings).unwrap();
        hub.stop();
        thread.join().unwrap();
    }

    #[test]
    fn counters_track_packets_and_sequence_gaps() {
        let hub = Arc::new(InputHub::new(true, 1.0));
        hub.publish(LOCALHOST, &KEY, processor_with(Probe::default()));
        let mut worker = Worker::new(Arc::clone(&hub), untouched_settings);
        let wires = sealed(6, |_| pointer(1));
        // Deliver seq 1, 2, 5, 6 and then the late 4: seq 3 and 4 were missing, and 4 turned up.
        let order = [0usize, 1, 4, 5, 3];
        let mut queue = order[1..].iter();
        let mut buf = wires[order[0]];
        let mut last = None;
        worker.burst(
            &mut buf,
            (38, LOCALHOST),
            |buf| {
                let wire = queue.next()?;
                *buf = wires[*wire];
                last = Some(*wire);
                Some((38, LOCALHOST))
            },
            Instant::now(),
        );
        assert_eq!(hub.packets(), 5);
        assert_eq!(hub.lost(), 1);
        assert_eq!(last, Some(3));
    }

    #[test]
    fn a_first_packet_above_one_counts_the_gap_before_it_and_early_arrivals_are_not_subtracted() {
        let lost = AtomicU64::new(0);
        let mut gaps = SeqGaps::default();
        // The sender starts at 1: seq 1..=4 never arrived before 5.
        gaps.observe(5, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 4);
        gaps.observe(8, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 6);
        // 7 was counted when 8 showed up, so its late arrival is taken off again...
        gaps.observe(7, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 5);
        // ...but 3 is below the first packet seen and must not eat into the other gaps.
        gaps.observe(3, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn the_lost_count_never_wraps_when_a_new_session_reset_it() {
        let lost = AtomicU64::new(0);
        let mut gaps = SeqGaps::default();
        gaps.observe(1, &lost);
        gaps.observe(4, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 2);
        // `publish` zeroes the count between the gap and the late arrival.
        lost.store(0, Ordering::Relaxed);
        gaps.observe(3, &lost);
        assert_eq!(lost.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_burst_is_one_inject_call_and_ten_thousand_packets_allocate_nothing() {
        const PACKETS: usize = 10_000;
        const BURST: usize = 50;

        let hub = Arc::new(InputHub::new(true, 1.0));
        let counter = Counter::default();
        hub.publish(LOCALHOST, &KEY, processor_with(counter.clone()));
        let mut worker = Worker::new(Arc::clone(&hub), untouched_settings);
        // Clicks, drags and wheel movement, so every branch of the state machine runs.
        let wires = sealed(PACKETS, |i| InputState {
            buttons: u8::try_from(i / 3 % 2).unwrap(),
            press: [u8::try_from(i / 6 % 256).unwrap(), 0, 0],
            modifiers: 0,
            dx: i16::try_from(i % 17).unwrap() - 8,
            dy: i16::try_from(i % 5).unwrap(),
            wheel_y: if i % 50 == 0 { 120 } else { 0 },
            wheel_x: 0,
        });
        worker.sync_generation();

        let before = allocations();
        for burst in wires.chunks(BURST) {
            let mut rest = burst[1..].iter();
            let mut buf = burst[0];
            worker.burst(
                &mut buf,
                (38, LOCALHOST),
                |buf| {
                    *buf = *rest.next()?;
                    Some((38, LOCALHOST))
                },
                Instant::now(),
            );
        }
        let allocated = allocations() - before;

        assert_eq!(hub.packets(), PACKETS as u64);
        assert!(counter.inputs.load(Ordering::Relaxed) > PACKETS);
        assert_eq!(
            counter.calls.load(Ordering::Relaxed),
            PACKETS / BURST,
            "every burst must reach the sink in exactly one call"
        );
        assert_eq!(
            allocated, 0,
            "the per-packet path allocated {allocated} times"
        );
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum PinchEv {
        Ctrl { up: bool },
        Wheel(i32),
    }

    #[derive(Clone, Default)]
    struct PinchProbe(Arc<Mutex<Vec<PinchEv>>>);

    impl InputSink for PinchProbe {
        fn inject(&mut self, inputs: &[INPUT]) -> u32 {
            let mut out = lock(&self.0);
            for input in inputs {
                match input.r#type {
                    t if t == INPUT_KEYBOARD => {
                        // SAFETY: `r#type == INPUT_KEYBOARD` selects the `ki` union field.
                        let ki = unsafe { input.Anonymous.ki };
                        if ki.wVk == VK_CONTROL {
                            out.push(PinchEv::Ctrl {
                                up: ki.dwFlags & KEYEVENTF_KEYUP != 0,
                            });
                        }
                    }
                    t if t == INPUT_MOUSE => {
                        // SAFETY: `r#type == INPUT_MOUSE` selects the `mi` union field.
                        let mi = unsafe { input.Anonymous.mi };
                        if mi.dwFlags & MOUSEEVENTF_WHEEL != 0 {
                            out.push(PinchEv::Wheel(mi.mouseData.cast_signed()));
                        }
                    }
                    _ => {}
                }
            }
            drop(out);
            u32::try_from(inputs.len()).unwrap()
        }
    }

    /// VERIFY A: a button-up Windows refused mid-session keeps the input thread ticking until a
    /// tick gets it through.
    #[test]
    fn worker_ticks_a_session_that_owes_a_refused_release() {
        #[derive(Clone, Default)]
        struct Refusing(Arc<AtomicBool>);

        impl InputSink for Refusing {
            fn inject(&mut self, inputs: &[INPUT]) -> u32 {
                if self.0.load(Ordering::Acquire) {
                    0
                } else {
                    u32::try_from(inputs.len()).unwrap()
                }
            }
        }

        let sink = Refusing::default();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let processor = processor_with(sink.clone());
        hub.publish(LOCALHOST, &KEY, Arc::clone(&processor));
        let mut worker = Worker::new(Arc::clone(&hub), untouched_settings);
        worker.sync_generation();
        let held = InputState {
            buttons: 1,
            press: [1, 0, 0],
            ..Default::default()
        };
        let released = InputState {
            press: [1, 0, 0],
            ..Default::default()
        };
        {
            let mut p = lock(&processor);
            p.apply(1, &held, 1.0, true);
            p.flush();
            sink.0.store(true, Ordering::Release);
            p.apply(2, &released, 1.0, true);
            p.flush();
        }
        assert!(worker.session_needs_tick());

        sink.0.store(false, Ordering::Release);
        worker.tick(Instant::now());
        assert!(!worker.session_needs_tick());
    }

    #[test]
    fn worker_tick_releases_an_expired_pinch_ctrl() {
        let hub = Arc::new(InputHub::new(true, 1.0));
        let probe = PinchProbe::default();
        hub.publish(LOCALHOST, &KEY, processor_with(probe.clone()));
        let mut worker = Worker::new(Arc::clone(&hub), untouched_settings);
        let wire = sealed(1, |_| InputState {
            modifiers: MODIFIER_CTRL,
            wheel_y: 30,
            ..Default::default()
        })[0];

        let mut buf = wire;
        worker.burst(&mut buf, (38, LOCALHOST), |_| None, Instant::now());
        assert!(worker.session_needs_tick());
        assert_eq!(
            *lock(&probe.0),
            [PinchEv::Ctrl { up: false }, PinchEv::Wheel(30)]
        );

        worker.tick(Instant::now());
        assert!(worker.session_needs_tick());

        thread::sleep(PINCH_CTRL_HOLD + Duration::from_millis(20));
        worker.tick(Instant::now());
        assert!(!worker.session_needs_tick());
        assert_eq!(
            *lock(&probe.0),
            [
                PinchEv::Ctrl { up: false },
                PinchEv::Wheel(30),
                PinchEv::Ctrl { up: true },
            ]
        );
    }

    #[test]
    fn a_lost_clear_packet_releases_pinch_ctrl_via_the_input_thread_timeout() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = rx.local_addr().unwrap().port();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let probe = PinchProbe::default();
        hub.publish(LOCALHOST, &KEY, processor_with(probe.clone()));
        let thread = spawn_input_thread(rx, Arc::clone(&hub), untouched_settings).unwrap();

        let sender = UdpInputSender::connect(SocketAddr::new(LOCALHOST, port), &KEY).unwrap();
        sender
            .send(&InputState {
                modifiers: MODIFIER_CTRL,
                wheel_y: 30,
                ..Default::default()
            })
            .unwrap();
        wait_for("pinch Ctrl down and wheel", || lock(&probe.0).len() == 2);

        // Never send a clear packet: the input thread's PINCH_RECV_TIMEOUT + Worker::tick must
        // inject Ctrl up shortly after PINCH_CTRL_HOLD.
        wait_for("pinch Ctrl release via timeout", || {
            lock(&probe.0).len() == 3
        });
        assert_eq!(
            *lock(&probe.0),
            [
                PinchEv::Ctrl { up: false },
                PinchEv::Wheel(30),
                PinchEv::Ctrl { up: true },
            ]
        );

        hub.stop();
        thread.join().unwrap();
    }

    #[test]
    fn oversized_datagram_stream_never_delays_pinch_ctrl_release() {
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = rx.local_addr().unwrap();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let probe = PinchProbe::default();
        hub.publish(LOCALHOST, &KEY, processor_with(probe.clone()));

        let base = Instant::now();
        let clock_ms = Arc::new(AtomicU64::new(0));
        let clock_ref = Arc::clone(&clock_ms);
        let hub_ref = Arc::clone(&hub);
        let thread = thread::spawn(move || {
            run_with_clock(&rx, &hub_ref, untouched_settings, move || {
                base + Duration::from_millis(clock_ref.load(Ordering::Acquire))
            });
        });

        let sender = UdpInputSender::connect(addr, &KEY).unwrap();
        sender
            .send(&InputState {
                modifiers: MODIFIER_CTRL,
                wheel_y: 30,
                ..Default::default()
            })
            .unwrap();
        wait_for("pinch Ctrl down and wheel", || lock(&probe.0).len() == 2);

        // Stream 200-byte datagrams, one every 50 ms on the injected clock for 1 s (20 steps).
        let junk = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut released_at_ms = None;
        for step in 1..=20u64 {
            let now_ms = step * 50;
            clock_ms.store(now_ms, Ordering::Release);
            junk.send_to(&[0xAA; 200], addr).unwrap();
            wait_for("oversized datagram counted", || hub.rejected() >= step);
            if released_at_ms.is_none() && lock(&probe.0).len() >= 3 {
                released_at_ms = Some(now_ms);
            }
        }

        hub.stop();
        thread.join().unwrap();

        assert_eq!(
            *lock(&probe.0),
            [
                PinchEv::Ctrl { up: false },
                PinchEv::Wheel(30),
                PinchEv::Ctrl { up: true },
            ],
            "oversized datagram stream must not keep Ctrl held"
        );
        let at = released_at_ms.expect("Ctrl up must be injected during the stream");
        assert!(
            (300..=400).contains(&at),
            "Ctrl released at {at} ms, expected 300-400 ms"
        );
    }

    /// AC-29 (FAILURE-2): a session that ends while `SendInput` refuses (lock screen / UAC) with a
    /// key and button held keeps those releases pending in the input worker and injects them on the
    /// next accepted tick or the next session's accepted flush.
    #[test]
    fn owed_releases_from_ended_session_inject_on_later_tick_and_later_session() {
        const VK_SHIFT: u16 = 0x10;

        #[derive(Clone, Default)]
        struct SwitchSink {
            refuse: Arc<AtomicBool>,
            accepted: Arc<Mutex<Vec<(u32, u32)>>>,
        }

        impl InputSink for SwitchSink {
            fn inject(&mut self, inputs: &[INPUT]) -> u32 {
                if self.refuse.load(Ordering::Acquire) {
                    return 0;
                }
                let mut out = lock(&self.accepted);
                for input in inputs {
                    // SAFETY: `r#type` identifies the active union member.
                    unsafe {
                        if input.r#type == INPUT_MOUSE {
                            out.push((INPUT_MOUSE, input.Anonymous.mi.dwFlags));
                        } else if input.r#type == INPUT_KEYBOARD {
                            out.push((
                                INPUT_KEYBOARD,
                                u32::from(input.Anonymous.ki.wVk)
                                    | (input.Anonymous.ki.dwFlags << 16),
                            ));
                        }
                    }
                }
                drop(out);
                u32::try_from(inputs.len()).unwrap()
            }
        }

        // Case 1: session ends under refusal, no new session; next accepted tick injects releases.
        let sink = SwitchSink::default();
        let hub = Arc::new(InputHub::new(true, 1.0));
        let proc1 = Arc::new(Mutex::new(HostInputProcessor::new(Box::new(sink.clone()))));
        let gen1 = hub.publish(LOCALHOST, &KEY, Arc::clone(&proc1));
        let mut worker = Worker::new(Arc::clone(&hub), untouched_settings);
        worker.sync_generation();
        {
            let mut p = lock(&proc1);
            p.apply(
                1,
                &InputState {
                    buttons: 1,
                    press: [1, 0, 0],
                    ..Default::default()
                },
                1.0,
                true,
            );
            p.flush();
            p.key_event("", VK_SHIFT, true, true);
        }
        lock(&sink.accepted).clear();

        sink.refuse.store(true, Ordering::Release);
        hub.unpublish(gen1);
        worker.sync_generation();
        assert!(worker.has_owed_releases());
        assert!(lock(&sink.accepted).is_empty());

        sink.refuse.store(false, Ordering::Release);
        worker.tick(Instant::now());
        assert!(!worker.has_owed_releases());
        let events = lock(&sink.accepted).clone();
        assert!(events.contains(&(INPUT_MOUSE, MOUSEEVENTF_LEFTUP)));
        assert!(events.contains(&(
            INPUT_KEYBOARD,
            u32::from(VK_SHIFT) | (KEYEVENTF_KEYUP << 16)
        )));

        // Case 2: session ends under refusal and a new session's burst arrives once unlocked.
        lock(&sink.accepted).clear();
        let proc2 = Arc::new(Mutex::new(HostInputProcessor::new(Box::new(sink.clone()))));
        let _gen2 = hub.publish(LOCALHOST, &KEY, Arc::clone(&proc2));
        worker.sync_generation();
        {
            let mut p = lock(&proc2);
            p.apply(
                1,
                &InputState {
                    buttons: 1,
                    press: [1, 0, 0],
                    ..Default::default()
                },
                1.0,
                true,
            );
            p.flush();
            p.key_event("", VK_SHIFT, true, true);
        }
        lock(&sink.accepted).clear();

        sink.refuse.store(true, Ordering::Release);
        let proc3 = Arc::new(Mutex::new(HostInputProcessor::new(Box::new(sink.clone()))));
        let _gen3 = hub.publish(LOCALHOST, &KEY, Arc::clone(&proc3));
        worker.sync_generation();
        assert!(worker.has_owed_releases());

        // Unlocked: new session sends a motion packet; its burst flushes the owed releases too.
        sink.refuse.store(false, Ordering::Release);
        let rx = UdpInputReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let tx = UdpInputSender::connect(rx.local_addr().unwrap(), &KEY).unwrap();
        tx.send(&InputState {
            dx: 8,
            ..Default::default()
        })
        .unwrap();
        let mut buf = [0u8; 64];
        let (len, from) = rx.recv_raw(&mut buf).unwrap();
        worker.burst(&mut buf, (len, from.ip()), |_| None, Instant::now());
        assert!(!worker.has_owed_releases());
        let events2 = lock(&sink.accepted).clone();
        assert!(events2.contains(&(INPUT_MOUSE, MOUSEEVENTF_LEFTUP)));
        assert!(events2.contains(&(
            INPUT_KEYBOARD,
            u32::from(VK_SHIFT) | (KEYEVENTF_KEYUP << 16)
        )));
    }
}
