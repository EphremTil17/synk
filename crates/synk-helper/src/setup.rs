//! Turning the helper on and off: the only code that changes the PC. Runs once, elevated, and
//! ends.

use std::io;
use std::time::Duration;

use windows_sys::Win32::Foundation::ERROR_SERVICE_MARKED_FOR_DELETE;

use crate::state::State;
use crate::{win32_error, REVISION};

mod windows;

#[cfg(test)]
mod tests;

/// How long an install waits for an earlier helper's service that is marked for deletion, which
/// lasts while any program holds it open.
const MARKED_WAIT: Duration = Duration::from_secs(10);

/// How long an uninstall waits for the service to be gone.
const GONE_WAIT: Duration = Duration::from_secs(5);

/// The parts of an installed helper, one small step each. A step that finds its work already done
/// succeeds, so everything can be run again over a half-finished install.
trait Machine {
    /// The user `sid` names, spelled as Windows does; an error for anything but a user.
    fn user(&mut self, sid: &str) -> io::Result<String>;

    fn state(&mut self) -> io::Result<Option<State>>;
    fn write_state(&mut self, state: &State) -> io::Result<()>;
    fn delete_state(&mut self) -> io::Result<()>;

    /// Keep the service from being started; false when there is none.
    fn disable_service(&mut self) -> io::Result<bool>;
    /// Stop the service and wait until its process has ended, so that its exe is free.
    fn stop_service(&mut self) -> io::Result<()>;
    /// Create the service, or set all of an existing one; either way it cannot be started yet.
    fn put_service(&mut self) -> io::Result<()>;
    /// Let `users` start the service, and nobody else but administrators do anything with it.
    fn admit_users(&mut self, users: &[String]) -> io::Result<()>;
    /// Let `user` start the service too and leave everything else about it as it is; false when
    /// there is none.
    fn admit_user(&mut self, user: &str) -> io::Result<bool>;
    fn enable_service(&mut self) -> io::Result<()>;
    fn delete_service(&mut self) -> io::Result<()>;
    /// Wait until the service manager no longer knows the service.
    fn service_gone(&mut self, wait: Duration) -> bool;

    fn make_folder(&mut self) -> io::Result<()>;
    fn has_exe(&mut self) -> bool;
    /// Move the installed exe out of the way, keeping it for [`Machine::restore_exe`].
    fn set_exe_aside(&mut self) -> io::Result<()>;
    /// Write this program's own image as the installed exe.
    fn write_exe(&mut self) -> io::Result<()>;
    /// Put the exe that was set aside back, if there is one.
    fn restore_exe(&mut self) -> io::Result<()>;
    /// Remove the exe that was set aside, if there is one.
    fn drop_old_exe(&mut self) -> io::Result<()>;
    fn remove_exe(&mut self) -> io::Result<()>;
    fn remove_folder(&mut self) -> io::Result<()>;

    fn add_event_source(&mut self) -> io::Result<()>;
    fn remove_event_source(&mut self) -> io::Result<()>;
    fn add_apps_entry(&mut self) -> io::Result<()>;
    fn remove_apps_entry(&mut self) -> io::Result<()>;
}

/// The entry point for `--install`.
pub(crate) fn install(sid: &str) -> io::Result<()> {
    install_on(&mut windows::Windows::new()?, sid)
}

/// The entry point for `--uninstall`.
pub(crate) fn uninstall() -> io::Result<()> {
    uninstall_from(&mut windows::Windows::new()?)
}

/// Install, update or repair the helper and turn it on for the user `sid`. When a step fails the
/// PC is left with the helper that worked before, or with none. A complete helper of a newer Synk
/// only gets the user.
fn install_on<M: Machine>(machine: &mut M, sid: &str) -> io::Result<()> {
    let user = machine.user(sid)?;
    let before = machine.state()?;
    if let Some(newer) = before.as_ref().filter(|state| state.revision > REVISION) {
        if machine.has_exe() && join_newer(machine, &user, newer)? {
            return Ok(());
        }
    }
    let had_service = claim_service(machine)?;
    // Only a complete helper can be put back.
    let working = before
        .as_ref()
        .filter(|_| had_service && machine.has_exe())
        .cloned();
    let result = put_in_place(machine, user, before);
    if result.is_err() {
        // The first error is the one to report; these are best effort.
        match working {
            Some(state) => {
                let _ = put_back(machine, &state);
            }
            None => {
                let _ = uninstall_from(machine);
            }
        }
    }
    result
}

/// Turn the helper of a newer Synk, whose state is `before`, on for `user` too. This Synk can use
/// it but does not know what it needs, so its program, its service's settings and its entries stay
/// as they are. False when its service is missing or marked for deletion: nothing is left to join.
fn join_newer<M: Machine>(machine: &mut M, user: &str, before: &State) -> io::Result<bool> {
    match machine.admit_user(user) {
        Ok(true) => {}
        Ok(false) => return Ok(false),
        Err(err) if is_marked(&err) => return Ok(false),
        Err(err) => return Err(err),
    }
    let mut state = before.clone();
    if !state.users.iter().any(|listed| listed == user) {
        state.users.push(user.to_owned());
    }
    // The service reads its users when it starts, so one that runs now must end. It is not kept
    // from being started again, which would be a setting: whoever starts it finds the new state.
    let result = machine
        .write_state(&state)
        .and_then(|()| machine.stop_service());
    if result.is_err() {
        // The right to start the service may stay behind: without the state it opens nothing.
        let _ = machine.write_state(before);
    }
    result.map(|()| true)
}

/// Make sure that nobody can start the service from here on; true when there is one. One that is
/// marked for deletion cannot be used again: wait for it to go.
fn claim_service<M: Machine>(machine: &mut M) -> io::Result<bool> {
    match machine.disable_service() {
        Err(err) if is_marked(&err) => {
            if machine.service_gone(MARKED_WAIT) {
                Ok(false)
            } else {
                Err(err)
            }
        }
        result => result,
    }
}

fn put_in_place<M: Machine>(
    machine: &mut M,
    user: String,
    before: Option<State>,
) -> io::Result<()> {
    machine.stop_service()?;
    let mut state = before.unwrap_or(State {
        revision: 0,
        users: Vec::new(),
    });
    if !state.users.contains(&user) {
        state.users.push(user);
    }
    machine.make_folder()?;
    machine.set_exe_aside()?;
    machine.write_exe()?;
    state.revision = REVISION;
    machine.put_service()?;
    machine.admit_users(&state.users)?;
    machine.add_event_source()?;
    machine.write_state(&state)?;
    machine.add_apps_entry()?;
    machine.enable_service()?;
    // The update is done; an old exe that cannot go now is only a leftover for the next time.
    let _ = machine.drop_old_exe();
    Ok(())
}

/// Undo a failed update: the exe, the users and the state of before.
fn put_back<M: Machine>(machine: &mut M, state: &State) -> io::Result<()> {
    machine.restore_exe()?;
    machine.put_service()?;
    machine.admit_users(&state.users)?;
    machine.write_state(state)?;
    machine.enable_service()
}

/// Remove the helper for every user. Every step runs whatever became of the others, but the record
/// that the helper is installed goes only once the service and the exe have: while it is there the
/// switch in Synk and the entry in Settings > Apps show that something is left, and can try again.
fn uninstall_from<M: Machine>(machine: &mut M) -> io::Result<()> {
    let mut result = Ok(());
    let mut step = |outcome: io::Result<()>| {
        if result.is_ok() {
            result = outcome;
        }
    };
    // Otherwise a Synk could start it again between the stop and the deletion. The deletion tells
    // whatever would be wrong here.
    let _ = machine.disable_service();
    step(machine.stop_service());
    step(machine.delete_service());
    let service_gone = machine.service_gone(GONE_WAIT);
    if !service_gone {
        step(Err(win32_error(ERROR_SERVICE_MARKED_FOR_DELETE)));
    }
    step(machine.remove_exe());
    let exe_gone = !machine.has_exe();
    step(machine.remove_folder());
    step(machine.remove_event_source());
    if service_gone && exe_gone {
        // The Apps entry last: without the state it can still start the removal again.
        step(machine.delete_state());
        step(machine.remove_apps_entry());
    }
    result
}

fn is_marked(err: &io::Error) -> bool {
    err.raw_os_error() == Some(ERROR_SERVICE_MARKED_FOR_DELETE.cast_signed())
}
