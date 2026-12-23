//! The notice for who types a longer text into the Notepad of the Microsoft Store at full speed, which
//! can garble it. It stays in Synk's window until it is answered. It only informs: how Synk types does
//! not depend on it.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use synk_core::SynkResult;
use tracing::warn;

use super::{lock, DaemonState, NotepadNotice};
use crate::notify::Note;

const NOTIFICATION: &str = "Text garbled in Notepad? Open Synk to fix it.";

/// The shortest text, in characters, that raises the notice.
const LONG: usize = 20;

/// Looks up the program in front.
pub(crate) type FrontProgram = fn() -> Option<PathBuf>;

/// Raise the notice if `text`, which is being typed, calls for it. Never waits: `front` is asked on a
/// thread of its own.
pub(super) fn consider(state: &Arc<DaemonState>, text: &str, front: FrontProgram) {
    if text.chars().nth(LONG - 1).is_none() || !state.input.enabled() || !state.may_raise() {
        return;
    }
    let state = Arc::clone(state);
    drop(tokio::task::spawn_blocking(move || {
        if front().is_some_and(|program| is_store_notepad(&program)) {
            state.raise_notepad_notice();
        }
    }));
}

impl DaemonState {
    /// Whether the notice, or this run's notification of it, is still to come.
    fn may_raise(&self) -> bool {
        let notice = lock(&self.prefs).notepad_notice;
        let to_come = match notice {
            NotepadNotice::Unseen => true,
            NotepadNotice::Open => !self.notepad_told.load(Ordering::Relaxed),
            NotepadNotice::Ended => false,
        };
        to_come && !self.input.types_slower()
    }

    fn raise_notepad_notice(&self) {
        let one_at_a_time = lock(&self.settings_gate);
        if !self.may_raise() {
            return;
        }
        self.notepad_told.store(true, Ordering::Relaxed);
        let written = self.write_prefs_locked(|prefs| prefs.notepad_notice = NotepadNotice::Open);
        drop(one_at_a_time);
        if let Err(err) = written {
            warn!(error = %err, "could not save the Notepad notice; it is not shown");
            return;
        }
        self.notifier().tell(Note::Say(NOTIFICATION.into()));
        self.notify_ui();
    }

    pub(crate) fn dismiss_notepad_notice(&self) -> SynkResult<()> {
        let _one_at_a_time = lock(&self.settings_gate);
        self.write_prefs_locked(|prefs| prefs.notepad_notice = NotepadNotice::Ended)
    }
}

/// `Notepad.exe` in its package's folder, not the one in the Windows folder.
fn is_store_notepad(program: &Path) -> bool {
    let is_notepad = |name: &str| name.eq_ignore_ascii_case("Notepad.exe");
    let in_package = |folder: &str| folder.starts_with("Microsoft.WindowsNotepad_");
    program
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_notepad)
        && (program.components()).any(|c| c.as_os_str().to_str().is_some_and(in_package))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_notepad_of_the_store_counts() {
        let store = r"C:\Program Files\WindowsApps\Microsoft.WindowsNotepad_11.0.0.0_x64__abc";
        assert!(is_store_notepad(
            &Path::new(store).join(r"Notepad\Notepad.exe")
        ));
        assert!(is_store_notepad(&Path::new(store).join("notepad.exe")));
        for other in [
            r"C:\Windows\System32\notepad.exe",
            r"C:\Windows\notepad.exe",
            r"C:\Program Files\Notepad++\notepad++.exe",
        ] {
            assert!(!is_store_notepad(Path::new(other)), "{other}");
        }
        assert!(!is_store_notepad(&Path::new(store).join("other.exe")));
    }
}
