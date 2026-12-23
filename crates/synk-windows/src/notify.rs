//! Windows notifications: what the phone sent, how sends from Explorer or a drop go, and what needs
//! the user's eyes while the window is closed. A click reaches `Activator` through COM, from the
//! pop-up or later from Notification Center; with Synk closed, Windows starts it with `EMBEDDING_ARG`
//! first. The installer's Start menu shortcut and registry key carry `APP_ID` and `ACTIVATOR`.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tracing::{debug, warn};
use windows::core::{h, Result, GUID, HSTRING};
use windows::Data::Xml::Dom::{IXmlNode, XmlDocument, XmlElement};
use windows::Win32::System::Com::{
    CoInitializeEx, CoRegisterClassObject, IClassFactory, CLSCTX_LOCAL_SERVER,
    COINIT_MULTITHREADED, REGCLS_MULTIPLEUSE,
};
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};

use crate::daemon::hub::MAX_ROWS;
use activator::Activator;

const APP_ID: &HSTRING = h!("EphremTil17.Synk");
const ACTIVATOR: GUID = GUID::from_u128(0x6D1C2B0E_5A7F_4E0B_9C43_8E2F7A61D9B4);

/// What Windows starts Synk with to deliver a click.
pub(crate) const EMBEDDING_ARG: &str = "-Embedding";

/// The group of the notifications about transfers, which leave Notification Center once seen.
const TRANSFERS: &HSTRING = h!("transfers");

/// At most one notification per this long; what arrives meanwhile is summarised in the next one.
const MIN_GAP: Duration = Duration::from_secs(3);

/// What the daemon tells the notifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Note {
    /// The file or folder of row `id` arrived from the phone.
    Received { id: String, name: String },
    /// An image from the phone's clipboard arrived.
    Image,
    /// How a send from Explorer or a drop is going.
    Send(String),
    /// Anything else, said as it is.
    Say(String),
    /// The user looked at the transfers: what was said about them goes.
    Viewed,
}

/// Where notifications go. The daemon talks to this, never to Windows, so tests can record
/// instead of showing notifications.
pub(crate) trait Notifier: Send + Sync {
    fn tell(&self, note: Note);
}

/// A notifier that shows nothing.
pub(crate) struct Silent;

impl Notifier for Silent {
    fn tell(&self, _note: Note) {}
}

/// What a click on a notification asks for. Rows are named by id: Windows hands back whatever text
/// it was given, so it never carries a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Click {
    Open,
    Transfers,
    Copy(Vec<String>),
    Folder(Vec<String>),
}

impl Click {
    fn to_args(&self) -> String {
        match self {
            Self::Open => "open".into(),
            Self::Transfers => "transfers".into(),
            Self::Copy(ids) => format!("copy:{}", ids.join(",")),
            Self::Folder(ids) => format!("folder:{}", ids.join(",")),
        }
    }

    fn parse(args: &str) -> Option<Self> {
        let ids = |list: &str| list.split(',').map(str::to_owned).collect();
        match args.split_once(':') {
            None if args == "open" => Some(Self::Open),
            None if args == "transfers" => Some(Self::Transfers),
            Some(("copy", list)) => Some(Self::Copy(ids(list))),
            Some(("folder", list)) => Some(Self::Folder(ids(list))),
            _ => None,
        }
    }
}

/// What happened since the last notification: what arrived, and every distinct line about a send
/// (one batch's "Sent ..." never hides under the next one's "Sending ...").
#[derive(Debug, Default)]
struct Pending {
    /// Id and name of each row received.
    items: Vec<(String, String)>,
    images: usize,
    sends: Vec<String>,
    said: Vec<String>,
}

impl Pending {
    fn add(&mut self, note: Note) {
        let push = |lines: &mut Vec<String>, line| {
            if !lines.contains(&line) {
                lines.push(line);
            }
        };
        match note {
            Note::Received { id, name } => {
                self.items.retain(|(known, _)| *known != id);
                self.items.push((id, name));
            }
            Note::Image => self.images += 1,
            Note::Send(line) => push(&mut self.sends, line),
            Note::Say(line) => push(&mut self.said, line),
            Note::Viewed => {
                self.items.clear();
                self.sends.clear();
            }
        }
    }

    const fn about_transfers(&self) -> bool {
        !self.items.is_empty() || !self.sends.is_empty()
    }

    const fn is_empty(&self) -> bool {
        !self.about_transfers() && self.images == 0 && self.said.is_empty()
    }

    fn lines(&self) -> Vec<String> {
        let images = match self.images {
            1 => "1 image".to_owned(),
            n => format!("{n} images"),
        };
        let received = match (self.items.as_slice(), self.images) {
            ([], 0) => None,
            ([], _) => Some(format!("Received {images} from your phone")),
            ([(_, name)], 0) => Some(format!("Received {name}")),
            ([(_, name)], _) => Some(format!("Received {name} and {images}")),
            (items, 0) => Some(format!("Received {} items from your phone", items.len())),
            (items, _) => Some(format!(
                "Received {} items and {images} from your phone",
                items.len()
            )),
        };
        let told = self.said.iter().chain(&self.sends).cloned();
        told.chain(received).collect()
    }

    /// The notification: its first line stands out, the rest sit under it. Names come from the phone:
    /// text goes in through the DOM, never as markup, and without the two characters a file name may
    /// hold and XML may not.
    fn to_xml(&self) -> Result<XmlDocument> {
        let xml = XmlDocument::new()?;
        xml.LoadXml(h!(
            "<toast><visual><binding template=\"ToastGeneric\"/></visual><actions/></toast>"
        ))?;
        let body = if self.about_transfers() {
            Click::Transfers
        } else {
            Click::Open
        };
        xml.DocumentElement()?
            .SetAttribute(h!("launch"), &body.to_args().into())?;

        let lines = self.lines();
        let (first, rest) = lines.split_at(1);
        let binding = xml.SelectSingleNode(h!("//binding"))?;
        for text in [first.concat(), rest.join("\n")] {
            if !text.is_empty() {
                let text = text.replace(['\u{FFFE}', '\u{FFFF}'], "\u{FFFD}");
                append(&xml, &binding, h!("text"))?.SetInnerText(&text.into())?;
            }
        }

        if !self.items.is_empty() {
            // The list holds no more rows than this, and Windows limits a notification's size.
            let newest = self.items.iter().rev().take(MAX_ROWS);
            let ids: Vec<String> = newest.map(|(id, _)| id.clone()).collect();
            let actions = xml.SelectSingleNode(h!("//actions"))?;
            for (label, click) in [
                (h!("Copy"), Click::Copy(ids.clone())),
                (h!("Open folder"), Click::Folder(ids)),
            ] {
                let action = append(&xml, &actions, h!("action"))?;
                action.SetAttribute(h!("content"), label)?;
                action.SetAttribute(h!("arguments"), &click.to_args().into())?;
            }
            let dismiss = append(&xml, &actions, h!("action"))?;
            dismiss.SetAttribute(h!("content"), h!("Dismiss"))?;
            dismiss.SetAttribute(h!("activationType"), h!("system"))?;
            dismiss.SetAttribute(h!("arguments"), h!("dismiss"))?;
        }
        Ok(xml)
    }
}

/// Add a new `tag` element at the end of `parent`.
fn append(xml: &XmlDocument, parent: &IXmlNode, tag: &HSTRING) -> Result<XmlElement> {
    let element = xml.CreateElement(tag)?;
    parent.AppendChild(&element)?;
    Ok(element)
}

type OnClick = Arc<dyn Fn(Click) + Send + Sync>;

/// Shows a Windows notification for what happens, at most one per `MIN_GAP`.
pub(crate) struct NativeNotifier {
    notes: Sender<Note>,
}

impl NativeNotifier {
    /// `on_click` is called on a thread of COM's.
    pub(crate) fn start(on_click: OnClick) -> Self {
        let (notes, queue) = mpsc::channel();
        let spawned = thread::Builder::new()
            .name("synk-notify".into())
            .spawn(move || {
                if let Err(err) = serve_clicks(&ACTIVATOR, on_click) {
                    warn!(error = %err, "clicks on notifications will not reach Synk");
                }
                let mut reported = false;
                coalesce(
                    &queue,
                    MIN_GAP,
                    |pending| match show(pending) {
                        Err(err) if !reported => {
                            reported = true;
                            warn!(error = %err, "Windows refused a notification; later refusals are only logged at debug level");
                        }
                        Err(err) => debug!(error = %err, "notification not shown"),
                        Ok(()) => {}
                    },
                    || {
                        if let Err(err) = remove_transfers() {
                            debug!(error = %err, "could not clear Notification Center");
                        }
                    },
                );
            });
        if let Err(err) = spawned {
            warn!(error = %err, "could not start the notification thread; notifications are off");
        }
        Self { notes }
    }
}

impl Notifier for NativeNotifier {
    fn tell(&self, note: Note) {
        let _ = self.notes.send(note);
    }
}

/// Collects notes and calls `show` with a summary: at once for the first one, and then no sooner
/// than `gap` after the previous call, with everything that arrived in between. `clear` is called
/// when the transfers were viewed. Returns when every sender is gone.
fn coalesce(
    queue: &Receiver<Note>,
    gap: Duration,
    mut show: impl FnMut(&Pending),
    mut clear: impl FnMut(),
) {
    let mut pending = Pending::default();
    let mut next = Instant::now();
    loop {
        let note = if pending.is_empty() {
            queue.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            queue.recv_timeout(next.saturating_duration_since(Instant::now()))
        };
        match note {
            Ok(note) => {
                if note == Note::Viewed {
                    clear();
                }
                pending.add(note);
            }
            Err(RecvTimeoutError::Timeout) => {
                show(&std::mem::take(&mut pending));
                next = Instant::now() + gap;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Take clicks for the class `clsid` in this thread's multithreaded apartment, until the process
/// ends. Returns the registration's cookie.
fn serve_clicks(clsid: &GUID, on_click: OnClick) -> Result<u32> {
    let factory: IClassFactory = Activator(on_click).into();
    // SAFETY: plain calls; COM takes its own reference to `factory`.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        CoRegisterClassObject(clsid, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE)
    }
}

/// Without the installer's shortcut Windows still accepts the call. `ToastNotifier::Setting` cannot tell
/// the two apart beforehand: it fails for every app that has not shown a notification yet.
fn show(pending: &Pending) -> Result<()> {
    let toast = ToastNotification::CreateToastNotification(&pending.to_xml()?)?;
    if pending.about_transfers() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        // A tag of its own: Windows replaces a notification with the same tag and group.
        toast.SetTag(&now.unwrap_or_default().as_millis().to_string().into())?;
        toast.SetGroup(TRANSFERS)?;
    }
    ToastNotificationManager::CreateToastNotifierWithId(APP_ID)?.Show(&toast)
}

fn remove_transfers() -> Result<()> {
    ToastNotificationManager::History()?.RemoveGroupWithId(TRANSFERS, APP_ID)
}

#[expect(
    clippy::inline_always,
    clippy::ref_as_ptr,
    reason = "in the code `#[implement]` generates"
)]
mod activator {
    use std::ffi::c_void;

    use windows::core::{implement, IUnknown, IUnknownImpl, Ref, Result, BOOL, GUID, PCWSTR};
    use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_POINTER};
    use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
    use windows::Win32::UI::Notifications::{
        INotificationActivationCallback, INotificationActivationCallback_Impl,
        NOTIFICATION_USER_INPUT_DATA,
    };

    use super::{Click, OnClick};

    /// Receives clicks. It holds no state of its own, so the class object is also the one instance
    /// it hands out.
    #[implement(IClassFactory, INotificationActivationCallback)]
    pub(super) struct Activator(pub(super) OnClick);

    impl IClassFactory_Impl for Activator_Impl {
        fn CreateInstance(
            &self,
            outer: Ref<IUnknown>,
            iid: *const GUID,
            object: *mut *mut c_void,
        ) -> Result<()> {
            if object.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: `object` is the caller's valid out-pointer and `iid` its interface id;
            // `QueryInterface` stores a counted reference there, or null when it fails.
            unsafe {
                object.write(std::ptr::null_mut());
                if !outer.is_null() {
                    return Err(CLASS_E_NOAGGREGATION.into());
                }
                self.QueryInterface(iid, object).ok()
            }
        }

        fn LockServer(&self, _lock: BOOL) -> Result<()> {
            Ok(())
        }
    }

    impl INotificationActivationCallback_Impl for Activator_Impl {
        fn Activate(
            &self,
            _app_id: &PCWSTR,
            args: &PCWSTR,
            _inputs: *const NOTIFICATION_USER_INPUT_DATA,
            _count: u32,
        ) -> Result<()> {
            if args.is_null() {
                return Ok(());
            }
            // SAFETY: Windows passes a NUL-terminated string that outlives the call.
            let args = String::from_utf16_lossy(unsafe { args.as_wide() });
            if let Some(click) = Click::parse(&args) {
                (self.0)(click);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use windows::core::{Interface, PCWSTR};
    use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_NOINTERFACE};
    use windows::Win32::System::Com::{CoCreateInstance, CoRevokeClassObject, IPersistFile};
    use windows::Win32::UI::Notifications::INotificationActivationCallback;

    use super::*;

    fn item(id: &str, name: &str) -> Note {
        Note::Received {
            id: id.into(),
            name: name.into(),
        }
    }

    fn pending(notes: &[Note]) -> Pending {
        let mut pending = Pending::default();
        for note in notes {
            pending.add(note.clone());
        }
        pending
    }

    #[test]
    fn the_summary_names_what_arrived() {
        let one = item("t-1", "photo.jpg");
        let three = [one.clone(), item("t-2", "b"), item("t-3", "c")];
        let lines = |notes: &[Note]| pending(notes).lines().join("\n");
        assert_eq!(lines(std::slice::from_ref(&one)), "Received photo.jpg");
        assert_eq!(
            lines(&[one.clone(), one.clone()]),
            "Received photo.jpg",
            "a row counts once"
        );
        assert_eq!(lines(&three), "Received 3 items from your phone");
        assert_eq!(lines(&[Note::Image]), "Received 1 image from your phone");
        assert_eq!(
            lines(&[one, Note::Image, Note::Image]),
            "Received photo.jpg and 2 images"
        );
        let mixed = [&three[..], &[Note::Image]].concat();
        assert_eq!(
            lines(&mixed),
            "Received 3 items and 1 image from your phone"
        );
    }

    /// Spec task 9: a batch's done or failed line survives the next batch's news in the same gap.
    #[test]
    fn every_send_line_in_one_gap_is_shown() {
        let sends = [
            "Sent 2 files to Pixel",
            "Sending a folder to Pixel",
            "Could not send a file to Pixel",
            "Sending a folder to Pixel",
        ];
        let mut notes: Vec<Note> = sends.map(|line| Note::Send(line.into())).into();
        notes.push(Note::Image);
        assert_eq!(
            pending(&notes).lines(),
            [
                "Sent 2 files to Pixel",
                "Sending a folder to Pixel",
                "Could not send a file to Pixel",
                "Received 1 image from your phone"
            ]
        );
    }

    /// The texts, the body's click and the buttons (content, arguments) as Windows reads them.
    fn read(notes: &[Note]) -> (Vec<String>, String, Vec<(String, String)>) {
        // Through text, as Windows gets it.
        let xml = XmlDocument::new().unwrap();
        xml.LoadXml(&pending(notes).to_xml().unwrap().GetXml().unwrap())
            .unwrap();
        let all = |tag: &HSTRING| {
            let nodes = xml.GetElementsByTagName(tag).unwrap();
            (0..nodes.Length().unwrap())
                .map(|i| nodes.Item(i).unwrap().cast::<XmlElement>().unwrap())
                .collect::<Vec<_>>()
        };
        let attribute =
            |node: &XmlElement, name: &HSTRING| node.GetAttribute(name).unwrap().to_string();
        (
            all(h!("text"))
                .iter()
                .map(|text| text.InnerText().unwrap().to_string())
                .collect(),
            attribute(&xml.DocumentElement().unwrap(), h!("launch")),
            all(h!("action"))
                .iter()
                .map(|a| (attribute(a, h!("content")), attribute(a, h!("arguments"))))
                .collect(),
        )
    }

    #[test]
    fn a_name_from_the_phone_is_text_never_markup() {
        let name = "<b>&\"x.jpg</text><action content='x'/> é日本";
        let (texts, launch, buttons) = read(&[item("t-7", &format!("{name}\u{FFFF}"))]);
        assert_eq!(texts, [format!("Received {name}\u{FFFD}")]);
        assert_eq!(launch, "transfers");
        let button = |label: &str, args: &str| (label.to_owned(), args.to_owned());
        assert_eq!(
            buttons,
            [
                button("Copy", "copy:t-7"),
                button("Open folder", "folder:t-7"),
                button("Dismiss", "dismiss"),
            ]
        );
    }

    #[test]
    fn only_received_items_get_buttons_and_only_transfers_open_activity() {
        let (texts, launch, buttons) = read(&[Note::Send("Sent".into()), Note::Say("Stop".into())]);
        assert_eq!(texts, ["Stop", "Sent"]);
        assert_eq!((launch.as_str(), buttons.len()), ("transfers", 0));
        for note in [Note::Image, Note::Say("Stop".into())] {
            let (_, launch, buttons) = read(&[note]);
            assert_eq!((launch.as_str(), buttons.len()), ("open", 0));
        }
    }

    #[test]
    fn a_click_reads_back_as_it_was_written_and_anything_else_is_ignored() {
        let ids = vec!["t-1".to_owned(), "t-2".to_owned()];
        for click in [
            Click::Open,
            Click::Transfers,
            Click::Copy(ids.clone()),
            Click::Folder(ids),
        ] {
            assert_eq!(Click::parse(&click.to_args()), Some(click));
        }
        for foreign in ["", "Open", "transfers:", "delete:t-1", "copy", ":t-1"] {
            assert_eq!(Click::parse(foreign), None, "{foreign:?}");
        }
    }

    #[test]
    fn a_burst_becomes_one_notification_per_gap_and_viewing_ends_what_waits() {
        let gap = Duration::from_millis(300);
        let (notes, queue) = mpsc::channel();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (shown, cleared) = (Arc::clone(&log), Arc::clone(&log));
        let worker = thread::spawn(move || {
            coalesce(
                &queue,
                gap,
                |pending| {
                    let entry = (Instant::now(), pending.lines().join("\n"));
                    shown.lock().unwrap().push(entry);
                },
                || {
                    let entry = (Instant::now(), "cleared".to_owned());
                    cleared.lock().unwrap().push(entry);
                },
            );
        });

        // The first one is shown at once; the next ones wait for the gap and are summarised.
        notes.send(item("t-0", "a.txt")).unwrap();
        thread::sleep(Duration::from_millis(50));
        for n in 1..5 {
            notes.send(item(&format!("t-{n}"), "b.txt")).unwrap();
        }
        thread::sleep(Duration::from_millis(350));
        // Seen before it was shown: only what is not about transfers is left to say.
        notes.send(item("t-5", "c.txt")).unwrap();
        notes.send(Note::Image).unwrap();
        notes.send(Note::Viewed).unwrap();
        thread::sleep(Duration::from_millis(400));
        notes.send(item("t-6", "d.txt")).unwrap();
        notes.send(Note::Viewed).unwrap();
        drop(notes);
        worker.join().unwrap();

        let log = std::mem::take(&mut *log.lock().unwrap());
        let texts: Vec<&str> = log.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(
            texts[..4],
            [
                "Received a.txt",
                "Received 4 items from your phone",
                "cleared",
                "Received 1 image from your phone",
            ]
        );
        assert_eq!(texts.last(), Some(&"cleared"));
        assert!(log[1].0 - log[0].0 >= gap);
        assert!(log[3].0 - log[1].0 >= gap);
    }

    /// Windows' path to a click, on a class of the test's own: the class object, an instance from it,
    /// the call. Every reference handed out is counted: releasing them frees nothing early, and
    /// ending the registration frees everything.
    #[test]
    fn a_click_arrives_through_com_and_every_reference_is_given_back() {
        const TEST_CLASS: GUID = GUID::from_u128(0x0E3C5B7A_91D4_4C52_8A1F_6B7D20C4E9F1);
        let clicks = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::clone(&clicks);
        let on_click: OnClick = Arc::new(move |click| heard.lock().unwrap().push(click));
        let held = Arc::downgrade(&on_click);

        thread::spawn(move || {
            let cookie = serve_clicks(&TEST_CLASS, on_click).unwrap();
            let click = |args: PCWSTR| {
                // SAFETY: the class is the one registered above; the strings outlive the call.
                unsafe {
                    let callback: INotificationActivationCallback =
                        CoCreateInstance(&TEST_CLASS, None, CLSCTX_LOCAL_SERVER).unwrap();
                    callback.Activate(None, args, &[]).unwrap();
                }
            };
            for args in [h!("copy:t-1"), h!("what:is this"), h!("transfers")] {
                click(PCWSTR(args.as_ptr()));
            }
            click(PCWSTR::null());
            // SAFETY: the cookie of the registration above, revoked once.
            unsafe { CoRevokeClassObject(cookie) }.unwrap();
        })
        .join()
        .unwrap();
        assert_eq!(
            *clicks.lock().unwrap(),
            [Click::Copy(vec!["t-1".into()]), Click::Transfers]
        );
        assert_eq!(held.strong_count(), 0, "nothing is left holding it");
    }

    #[test]
    fn each_instance_is_one_counted_reference() {
        let on_click: OnClick = Arc::new(|_| {});
        let held = Arc::downgrade(&on_click);
        let factory: IClassFactory = Activator(on_click).into();
        let count = || {
            // SAFETY: `factory` is alive, and the raw `AddRef` is balanced by the raw `Release`,
            // which returns the count before both.
            unsafe {
                let (vtable, raw) = (&factory.vtable().base__, factory.as_raw());
                (vtable.AddRef)(raw);
                (vtable.Release)(raw)
            }
        };
        assert_eq!(count(), 1);
        // SAFETY: plain calls on a live class object.
        unsafe {
            let first: INotificationActivationCallback = factory.CreateInstance(None).unwrap();
            let second: INotificationActivationCallback = factory.CreateInstance(None).unwrap();
            assert_eq!(count(), 3);
            drop(first);
            assert_eq!(count(), 2);

            let refused = factory.CreateInstance::<_, IPersistFile>(None).unwrap_err();
            assert_eq!(refused.code(), E_NOINTERFACE);
            let refused = factory
                .CreateInstance::<_, INotificationActivationCallback>(&second)
                .unwrap_err();
            assert_eq!(refused.code(), CLASS_E_NOAGGREGATION);
            assert_eq!(count(), 2, "a refusal hands nothing out");

            drop(factory);
            assert_eq!(held.strong_count(), 1, "the instance keeps it alive");
            drop(second);
        }
        assert_eq!(held.strong_count(), 0);
    }
}
