//! Native Windows notifications for what the phone sends and for sends started from Explorer or a
//! drop, so neither goes unnoticed while the window is closed. The notification is a balloon raised on Synk's own tray icon: Windows shows it
//! as a toast, keeps it in Notification Center and holds it back under Do Not Disturb, and no
//! second icon appears.

use std::mem::{size_of, zeroed};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use tauri::AppHandle;
use tracing::{debug, warn};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_INFO, NIIF_INFO, NIM_MODIFY, NOTIFYICONDATAW,
};

/// At most one notification per this long; what arrives meanwhile is summarised in the next one.
const MIN_GAP: Duration = Duration::from_secs(3);

const TITLE: &str = "Synk";

static REFUSAL_REPORTED: AtomicBool = AtomicBool::new(false);

/// The id the tray is built with (`tray::init_tray`).
const TRAY_ID: &str = "synk-tray";

/// The tray library numbers its icons from 1 and Synk has one, but the number is not exposed: the
/// first few are tried.
const TRAY_UIDS: std::ops::RangeInclusive<u32> = 1..=4;

#[expect(
    clippy::cast_possible_truncation,
    reason = "the size of a small struct"
)]
const NOTIFY_ICON_DATA_SIZE: u32 = size_of::<NOTIFYICONDATAW>() as u32;

/// What arrived from the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Received {
    File,
    Image,
}

/// Where notifications go. The daemon talks to this, never to Windows, so tests can record
/// instead of showing notifications.
pub(crate) trait Notifier: Send + Sync {
    /// Something arrived from the phone.
    fn received(&self, what: Received);
    /// Say `text` as it is (how a send from Explorer or a drop is going).
    fn say(&self, text: &str);
}

/// A notifier that shows nothing.
pub(crate) struct Silent;

impl Notifier for Silent {
    fn received(&self, _what: Received) {}
    fn say(&self, _text: &str) {}
}

/// One thing to tell the user.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Note {
    Received(Received),
    Say(String),
}

/// What happened since the last notification: counts of what arrived, and every distinct line
/// about a send (one batch's "Sent ..." never hides under the next one's "Sending ...").
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Pending {
    files: u32,
    images: u32,
    said: Vec<String>,
}

impl Pending {
    fn add(&mut self, note: Note) {
        match note {
            Note::Received(Received::File) => self.files += 1,
            Note::Received(Received::Image) => self.images += 1,
            Note::Say(text) => {
                if !self.said.contains(&text) {
                    self.said.push(text);
                }
            }
        }
    }

    fn body(&self) -> String {
        let plural =
            |n: u32, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let received = match (self.files, self.images) {
            (0, 0) => None,
            (files, 0) => Some(format!(
                "Received {} from your phone",
                plural(files, "file", "files")
            )),
            (0, images) => Some(format!(
                "Received {} from your phone",
                plural(images, "image", "images")
            )),
            (files, images) => Some(format!(
                "Received {} and {} from your phone",
                plural(files, "file", "files"),
                plural(images, "image", "images")
            )),
        };
        self.said
            .iter()
            .cloned()
            .chain(received)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Shows a Windows notification for what happens, at most one per `MIN_GAP`.
pub(crate) struct NativeNotifier {
    events: Sender<Note>,
}

impl NativeNotifier {
    pub(crate) fn start(app: AppHandle) -> Self {
        let (events, queue) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("synk-notify".into())
            .spawn(move || coalesce(&queue, MIN_GAP, |body| show_on_tray(&app, body)));
        if let Err(err) = spawned {
            warn!(error = %err, "could not start the notification thread; notifications are off");
        }
        Self { events }
    }
}

impl Notifier for NativeNotifier {
    fn received(&self, what: Received) {
        let _ = self.events.send(Note::Received(what));
    }

    fn say(&self, text: &str) {
        let _ = self.events.send(Note::Say(text.to_owned()));
    }
}

/// Collects events and calls `show` with a summary: at once for the first one, and then no sooner
/// than `gap` after the previous call, with everything that arrived in between. Returns when every
/// sender is gone.
fn coalesce(queue: &Receiver<Note>, gap: Duration, mut show: impl FnMut(&str)) {
    let mut last_shown: Option<Instant> = None;
    while let Ok(first) = queue.recv() {
        let mut pending = Pending::default();
        pending.add(first);
        let due = last_shown.map(|at| at + gap);
        while let Some(wait) = due.and_then(|due| due.checked_duration_since(Instant::now())) {
            match queue.recv_timeout(wait) {
                Ok(more) => pending.add(more),
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
            }
        }
        show(&pending.body());
        last_shown = Some(Instant::now());
    }
}

/// Copy `text` into the fixed-size UTF-16 field `dst`, cut short if needed and NUL-terminated.
fn put(dst: &mut [u16], text: &str) {
    let room = dst.len() - 1;
    let mut written = 0;
    for unit in text.encode_utf16().take(room) {
        dst[written] = unit;
        written += 1;
    }
    dst[written] = 0;
}

/// Raise `body` as a balloon on Synk's tray icon. The icon belongs to the main thread's event
/// loop, so the call runs there.
fn show_on_tray(app: &AppHandle, body: &str) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        debug!("there is no tray icon to notify from");
        return;
    };
    let body = body.to_owned();
    let shown = tray.with_inner_tray_icon(move |inner| raise_balloon(inner.window_handle(), &body));
    if !matches!(shown, Ok(true)) {
        // Once: it means the tray library numbers its icons differently from what `TRAY_UIDS`
        // assumes (tray-icon 0.27), and then no notification is ever shown.
        if REFUSAL_REPORTED.swap(true, Ordering::Relaxed) {
            debug!("Windows refused the notification");
        } else {
            warn!("Windows refused the notification: no tray icon id in 1..=4 accepted it");
        }
    }
}

/// Ask the shell to show a balloon on the tray icon owned by `owner`, changing nothing else about it.
fn raise_balloon(owner: HWND, body: &str) -> bool {
    TRAY_UIDS.into_iter().any(|uid| {
        // SAFETY: NOTIFYICONDATAW is plain data for which all-zero is a valid empty value.
        let mut data: NOTIFYICONDATAW = unsafe { zeroed() };
        data.cbSize = NOTIFY_ICON_DATA_SIZE;
        data.hWnd = owner;
        data.uID = uid;
        data.uFlags = NIF_INFO;
        data.dwInfoFlags = NIIF_INFO;
        put(&mut data.szInfoTitle, TITLE);
        put(&mut data.szInfo, body);
        // SAFETY: `data` is fully initialised and outlives the call. An id that does not belong to
        // the icon makes the call fail without effect.
        unsafe { Shell_NotifyIconW(NIM_MODIFY, &raw const data) != 0 }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[test]
    fn the_summary_names_what_arrived() {
        let say = |files, images| {
            Pending {
                files,
                images,
                said: Vec::new(),
            }
            .body()
        };
        assert_eq!(say(1, 0), "Received 1 file from your phone");
        assert_eq!(say(3, 0), "Received 3 files from your phone");
        assert_eq!(say(0, 1), "Received 1 image from your phone");
        assert_eq!(say(2, 4), "Received 2 files and 4 images from your phone");
        let mut pending = Pending::default();
        pending.add(Note::Say("Sending 3 files to Pixel".into()));
        assert_eq!(pending.body(), "Sending 3 files to Pixel");
        pending.add(Note::Received(Received::File));
        assert_eq!(
            pending.body(),
            "Sending 3 files to Pixel\nReceived 1 file from your phone"
        );
    }

    /// Spec task 9: a batch's done or failed line survives the next batch's news in the same gap.
    #[test]
    fn every_send_line_in_one_gap_is_shown() {
        let mut pending = Pending::default();
        for line in [
            "Sent 2 files to Pixel",
            "Sending a folder to Pixel",
            "Could not send a file to Pixel",
            "Sending a folder to Pixel",
        ] {
            pending.add(Note::Say(line.into()));
        }
        pending.add(Note::Received(Received::Image));
        assert_eq!(
            pending.body(),
            "Sent 2 files to Pixel\nSending a folder to Pixel\nCould not send a file to Pixel\n\
             Received 1 image from your phone"
        );
    }

    #[test]
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the assertions borrow the guarded vector to the end of the test"
    )]
    fn a_burst_becomes_one_notification_per_gap() {
        let (events, queue) = mpsc::channel();
        let shown = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&shown);
        let worker = thread::spawn(move || {
            coalesce(&queue, Duration::from_millis(300), |body| {
                sink.lock().unwrap().push((Instant::now(), body.to_owned()));
            });
        });

        // The first one is shown at once; the next ones wait for the gap and are summarised.
        events.send(Note::Received(Received::File)).unwrap();
        thread::sleep(Duration::from_millis(50));
        for _ in 0..4 {
            events.send(Note::Received(Received::File)).unwrap();
        }
        events.send(Note::Received(Received::Image)).unwrap();
        thread::sleep(Duration::from_millis(500));
        drop(events);
        worker.join().unwrap();

        let shown = shown.lock().unwrap();
        let bodies: Vec<&str> = shown.iter().map(|(_, body)| body.as_str()).collect();
        assert_eq!(
            bodies,
            [
                "Received 1 file from your phone",
                "Received 4 files and 1 image from your phone"
            ]
        );
        assert!(shown[1].0 - shown[0].0 >= Duration::from_millis(250));
    }

    #[test]
    fn long_text_is_cut_to_the_field() {
        let mut field = [0xFFFFu16; 8];
        put(&mut field, "0123456789");
        assert_eq!(field[7], 0);
        assert_eq!(String::from_utf16_lossy(&field[..7]), "0123456");
    }
}
