//! The injector: takes one client's input events from the pipe, decides whether the desktop in
//! front may have them, and hands them to `SendInput`. It runs with system rights in the user's
//! session and lives as long as its connection.

use std::io;
use std::os::windows::io::OwnedHandle;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::ERROR_GEN_FAILURE;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::INPUT;

use crate::eventlog::Entry;
use crate::pipe::Pipe;
use crate::wire::{record_count, Event, HEAD_LEN, MAX_RECORDS, RECORD_LEN};
use crate::{speed, system_dir, win32_error, PROTOCOL};

mod windows;

#[cfg(test)]
mod tests;

/// A client that says nothing for this long after connecting is given up.
const HELLO_WAIT: Duration = Duration::from_secs(5);

/// At the end of a connection a refused release is tried again this often, for this long.
const RELEASE_RETRY: Duration = Duration::from_millis(20);
const RELEASE_FOR: Duration = Duration::from_secs(1);

/// The user's own desktop, and the secure one that shows UAC prompts, but also the lock and
/// sign-in screens and the Ctrl+Alt+Del menu.
const USER_DESKTOP: &str = "Default";
const SECURE_DESKTOP: &str = "Winlogon";

/// What the injector asks of Windows.
trait System {
    /// Move this thread to the desktop that receives input now, and return that desktop's name.
    fn follow_input_desktop(&mut self) -> io::Result<String>;
    /// The full path of the program whose window is in front on this thread's desktop.
    fn program_in_front(&mut self) -> Option<String>;
    /// Whether the session is locked now; `None` when Windows does not say.
    fn locked(&mut self) -> Option<bool>;
    /// `SendInput`: how many of `inputs` were accepted, from the front.
    fn send(&mut self, inputs: &[INPUT]) -> usize;
    /// Have `entry` written to the Event Log, without waiting for that.
    fn note(&mut self, entry: Entry<'static>);
}

/// Serve the client of `pipe` until it leaves or the process `service` ends.
pub(crate) fn run(pipe: OwnedHandle, service: OwnedHandle) -> io::Result<()> {
    // Slower is no reason to fail.
    speed::prefer_speed().for_each(drop);
    let consent = format!(r"{}\consent.exe", system_dir()?);
    let pipe = Pipe::from_handle(pipe)?.with_stop(service);
    serve(pipe, Injector::new(windows::Windows::new(), consent));
    Ok(())
}

/// Why a connection ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// The client left, never said hello, or the service ended.
    Gone,
    /// The client speaks another protocol; it was told this one's.
    OtherProtocol,
    /// The client sent something that is not an input event.
    Invalid,
}

fn serve<S: System>(mut pipe: Pipe, mut injector: Injector<S>) {
    // Whatever ends the connection, a bug included, nothing may stay pressed.
    let end = catch_unwind(AssertUnwindSafe(|| {
        injector.connection(&mut pipe).unwrap_or(End::Gone)
    }));
    injector.release_all();
    match end {
        Ok(End::Gone | End::OtherProtocol) => {}
        Ok(End::Invalid) => injector.system.note(Entry::ClientRefused(
            "it sent something that is not an input event".into(),
        )),
        Err(_) => injector.system.note(Entry::Failed {
            what: "The injector ended because of a bug",
            error: win32_error(ERROR_GEN_FAILURE),
        }),
    }
}

struct Injector<S> {
    system: S,
    /// The one program that may receive input on the secure desktop.
    consent: String,
    /// The presses Windows accepted from here and holds down.
    held: Vec<Event>,
    visit: Visit,
    /// The desktop could not be followed, and that was noted.
    lost: bool,
}

/// What was noted about the current stay on the secure desktop, so that each is noted once.
#[derive(Default)]
struct Visit {
    served: bool,
    held_back: bool,
    /// Input was held back while Windows named no program in front, which is so for a moment
    /// whenever a prompt opens.
    nobody_in_front: bool,
}

impl<S: System> Injector<S> {
    const fn new(system: S, consent: String) -> Self {
        Self {
            system,
            consent,
            held: Vec::new(),
            visit: Visit {
                served: false,
                held_back: false,
                nobody_in_front: false,
            },
            lost: false,
        }
    }

    /// Greet the client and answer its frames until it leaves (an error) or breaks the rules.
    fn connection(&mut self, pipe: &mut Pipe) -> io::Result<End> {
        let mut hello = [0u8];
        pipe.read_exact(&mut hello, Instant::now() + HELLO_WAIT)?;
        pipe.write_all_untimed(&[PROTOCOL])?;
        if hello != [PROTOCOL] {
            return Ok(End::OtherProtocol);
        }
        let mut events = [Event::Wheel(0); MAX_RECORDS];
        let mut records = [[0u8; RECORD_LEN]; MAX_RECORDS];
        loop {
            let mut head = [0u8; HEAD_LEN];
            pipe.read_exact_untimed(&mut head)?;
            let Some(count) = record_count(head) else {
                return Ok(End::Invalid);
            };
            pipe.read_exact_untimed(records[..count].as_flattened_mut())?;
            for (event, record) in events.iter_mut().zip(&records[..count]) {
                let Some(decoded) = Event::decode(record) else {
                    return Ok(End::Invalid);
                };
                *event = decoded;
            }
            let accepted = self.inject(&events[..count]);
            let accepted = u16::try_from(accepted).unwrap_or(u16::MAX);
            pipe.write_all_untimed(&accepted.to_le_bytes())?;
        }
    }

    /// Pass one batch on, if the desktop in front may have it; returns how many of its events
    /// Windows accepted.
    fn inject(&mut self, batch: &[Event]) -> usize {
        let Some(desktop) = self.follow() else {
            return 0;
        };
        // A release of this injector's own press takes something back and adds nothing, so it goes
        // out even on the lock screen, where a held Ctrl would spoil the PIN.
        if self.only_releases_what_is_held(batch) {
            return self.send(batch);
        }
        if !self.may_have_input(&desktop) {
            return 0;
        }
        let accepted = self.send(batch);
        if desktop == SECURE_DESKTOP && accepted > 0 && !self.visit.served {
            self.visit.served = true;
            self.system.note(Entry::PromptServed);
        }
        accepted
    }

    /// Move to the desktop that receives input. Without it there is nowhere to send anything.
    fn follow(&mut self) -> Option<String> {
        match self.system.follow_input_desktop() {
            Ok(desktop) => {
                if desktop != SECURE_DESKTOP {
                    let visit = std::mem::take(&mut self.visit);
                    if visit.nobody_in_front && !visit.served && !visit.held_back {
                        self.system.note(Entry::HeldBack { front: None });
                    }
                }
                Some(desktop)
            }
            Err(error) => {
                if !self.lost {
                    self.lost = true;
                    self.system.note(Entry::Failed {
                        what: "The desktop that receives input could not be used",
                        error,
                    });
                }
                None
            }
        }
    }

    /// The policy. The user's own desktop may have input unless the session is locked; the secure
    /// one only while the UAC prompt is in front and the session is known to be unlocked. Asked
    /// anew for every batch, the lock state last, so that nothing old decides.
    fn may_have_input(&mut self, desktop: &str) -> bool {
        match desktop {
            USER_DESKTOP => self.system.locked() != Some(true),
            SECURE_DESKTOP => {
                let front = self.system.program_in_front();
                let is_prompt = front
                    .as_ref()
                    .is_some_and(|path| path.eq_ignore_ascii_case(&self.consent));
                let unlocked = self.system.locked() == Some(false);
                if !is_prompt && unlocked {
                    if front.is_none() {
                        self.visit.nobody_in_front = true;
                    } else if !self.visit.held_back {
                        self.visit.held_back = true;
                        self.system.note(Entry::HeldBack { front });
                    }
                }
                is_prompt && unlocked
            }
            _ => false,
        }
    }

    fn only_releases_what_is_held(&self, batch: &[Event]) -> bool {
        batch.iter().enumerate().all(|(at, event)| {
            event.is_release()
                && self.held.iter().any(|press| press.same_target(*event))
                && !batch[..at].iter().any(|other| other.same_target(*event))
        })
    }

    /// Hand `events` (at most [`MAX_RECORDS`]) to Windows and keep track of what it now holds.
    fn send(&mut self, events: &[Event]) -> usize {
        let mut inputs = [Event::Wheel(0).to_input(); MAX_RECORDS];
        for (input, event) in inputs.iter_mut().zip(events) {
            *input = event.to_input();
        }
        let accepted = self.system.send(&inputs[..events.len()]).min(events.len());
        for event in &events[..accepted] {
            if event.is_release() {
                self.held.retain(|press| !press.same_target(*event));
            } else if event.is_press() && !self.held.iter().any(|press| press.same_target(*event)) {
                self.held.push(*event);
            }
        }
        accepted
    }

    /// Let go of everything still held, on whatever desktop has the input.
    fn release_all(&mut self) {
        let started = Instant::now();
        while !self.held.is_empty() {
            // Also when it cannot be followed: the thread's old desktop may still take it.
            self.follow();
            let releases: Vec<Event> = self
                .held
                .iter()
                .take(MAX_RECORDS)
                .map(|press| press.released())
                .collect();
            if self.send(&releases) == releases.len() {
                continue;
            }
            if started.elapsed() >= RELEASE_FOR {
                return;
            }
            std::thread::sleep(RELEASE_RETRY);
        }
    }
}
