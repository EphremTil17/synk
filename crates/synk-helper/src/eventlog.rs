//! Entries in Windows' Application log, the helper's only record. Nothing the user typed ever goes
//! in one.

use std::io;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;

use windows_sys::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_INFORMATION_TYPE,
    EVENTLOG_WARNING_TYPE, REPORT_EVENT_TYPE,
};

use crate::{wide, DISPLAY_NAME};

#[derive(Debug)]
pub(crate) enum Entry<'a> {
    /// Something the helper needs did not work.
    Failed { what: &'a str, error: io::Error },
    /// A client was sent away, or ended for what it sent.
    ClientRefused(String),
    /// The phone's input reached a UAC prompt.
    PromptServed,
    /// Input was held back on the secure desktop of an unlocked PC, because the program in front
    /// is not the UAC prompt. `None` when Windows did not say which one it is.
    HeldBack { front: Option<String> },
}

impl Entry<'_> {
    /// The message file has the text `%1` for the ids 1..=1000 and nothing for others, so the
    /// severity is only in the entry's type.
    pub(crate) const fn id(&self) -> u32 {
        match self {
            Self::Failed { .. } => 1,
            Self::ClientRefused(_) => 2,
            Self::PromptServed => 3,
            Self::HeldBack { .. } => 4,
        }
    }

    const fn severity(&self) -> REPORT_EVENT_TYPE {
        match self {
            Self::PromptServed => EVENTLOG_INFORMATION_TYPE,
            Self::Failed { .. } | Self::ClientRefused(_) | Self::HeldBack { .. } => {
                EVENTLOG_WARNING_TYPE
            }
        }
    }

    pub(crate) fn text(&self) -> String {
        match self {
            Self::Failed { what, error } => format!("{what}: {error}"),
            Self::ClientRefused(why) => format!("A program was refused: {why}."),
            Self::PromptServed => "The phone's input was passed on to a UAC prompt.".into(),
            Self::HeldBack { front } => format!(
                "The phone's input was held back on the secure desktop: the program in front is \
                 {}, not the UAC prompt.",
                front.as_deref().unwrap_or("unknown")
            ),
        }
    }
}

/// Writes entries on a thread of its own, one after another: the injector must not wait for the
/// Event Log while Synk waits for its answer or a button is to be released.
#[derive(Debug)]
pub(crate) struct Log {
    /// `None` once no more entries come, and when there is no thread to write them.
    entries: Option<Sender<Entry<'static>>>,
    writer: Option<JoinHandle<()>>,
}

impl Log {
    pub(crate) fn new(mut write: impl FnMut(&Entry<'_>) + Send + 'static) -> Self {
        let (entries, waiting) = mpsc::channel();
        let writer = std::thread::Builder::new()
            .spawn(move || waiting.iter().for_each(|entry| write(&entry)))
            .ok();
        Self {
            entries: Some(entries),
            writer,
        }
    }

    /// Hand `entry` over; returns at once.
    pub(crate) fn note(&self, entry: Entry<'static>) {
        if let Some(entries) = &self.entries {
            let _ = entries.send(entry);
        }
    }
}

impl Drop for Log {
    /// Wait until every entry is written.
    fn drop(&mut self) {
        self.entries = None;
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}

/// Write `entry`. There is nobody to tell when that fails, so it is not told.
pub(crate) fn write(entry: &Entry<'_>) {
    let (source, text) = (wide(DISPLAY_NAME), wide(&entry.text()));
    let strings = [text.as_ptr()];
    // SAFETY: the source name, the one string and the array holding it outlive the calls; the log
    // handle is closed once.
    unsafe {
        let log = RegisterEventSourceW(null(), source.as_ptr());
        if log.is_null() {
            return;
        }
        ReportEventW(
            log,
            entry.severity(),
            0,
            entry.id(),
            null_mut(),
            1,
            0,
            strings.as_ptr(),
            null(),
        );
        DeregisterEventSource(log);
    }
}
