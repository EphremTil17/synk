//! The service: owns the pipe, checks who connected and starts one injector per user session.
//! It never reads a byte a client sent, and never injects anything itself.

use std::io;
use std::time::{Duration, Instant};

use crate::eventlog::Entry;
use crate::state;

mod spawn;
mod windows;

#[cfg(test)]
mod tests;

/// With no injector alive for this long the service stops itself.
const IDLE: Duration = Duration::from_secs(10);

/// How long a replaced injector has to release what it holds.
const REPLACED_WAIT: Duration = Duration::from_secs(1);

/// How long all injectors together have when the service stops.
const STOP_WAIT: Duration = Duration::from_secs(2);

/// Who is at the other end of the pipe, from the kernel's own record of the client.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    user: String,
    session: u32,
}

/// What the service was waiting for.
enum Happened<C> {
    Stop,
    Connected(C),
    /// The injector at this place in the list ended.
    Ended(usize),
    TimedOut,
}

/// What the service asks of Windows. Dropping a `Client` closes the service's end of its pipe.
trait Host {
    type Client;
    type Injector;
    /// Wait for whatever is first; a listening pipe instance exists all the time.
    fn next(
        &mut self,
        live: &[Served<Self::Client, Self::Injector>],
        timeout: Option<Duration>,
    ) -> io::Result<Happened<Self::Client>>;
    fn identify(&mut self, client: &Self::Client) -> io::Result<Identity>;
    /// The SID of the user logged on to `session`.
    fn session_user(&mut self, session: u32) -> io::Result<String>;
    fn start_injector(&mut self, client: &Self::Client, session: u32)
        -> io::Result<Self::Injector>;
    /// Cut the client off, so that its injector releases everything and ends.
    fn disconnect(&mut self, client: &Self::Client);
    fn ended_within(&mut self, injector: &Self::Injector, wait: Duration) -> bool;
    fn kill(&mut self, injector: &Self::Injector);
    /// Stop taking clients; a client that got in just before comes back, and then listening goes
    /// on.
    fn stop_listening(&mut self) -> Option<Self::Client>;
    /// The service is about to stop.
    fn stopping(&mut self);
    fn note(&mut self, entry: &Entry<'_>);
}

/// A connection and the injector that serves it.
struct Served<C, I> {
    session: u32,
    client: C,
    injector: I,
}

/// What this run of the service has written to the Event Log. A Synk that is turned away tries
/// again ten times a second, which must not fill the log with one and the same entry.
#[derive(Default)]
struct Noted(Vec<String>);

impl Noted {
    /// Write `entry` unless the same one was written before.
    fn once<H: Host>(&mut self, host: &mut H, entry: &Entry<'_>) {
        let text = entry.text();
        if !self.0.contains(&text) {
            host.note(entry);
            self.0.push(text);
        }
    }
}

/// The entry point for `--service`.
pub(crate) fn run() -> io::Result<()> {
    windows::dispatch()
}

/// The users the helper is turned on for. Read once: an install stops the service first.
fn installed_users() -> io::Result<Vec<String>> {
    Ok(state::read()?.map_or_else(Vec::new, |state| state.users))
}

/// Serve clients until told to stop or idle.
fn serve<H: Host>(host: &mut H, users: &[String]) -> io::Result<()> {
    let mut live = Vec::new();
    let mut noted = Noted::default();
    let result = loop {
        let timeout = live.is_empty().then_some(IDLE);
        let client = match host.next(&live, timeout) {
            Ok(Happened::Connected(client)) => client,
            Ok(Happened::Ended(at)) => {
                // Closing the service's end, without disconnecting, lets the client read an answer
                // that is still on its way and then see that nobody is there.
                live.swap_remove(at);
                continue;
            }
            Ok(Happened::TimedOut) => match host.stop_listening() {
                Some(client) => client,
                None => break Ok(()),
            },
            Ok(Happened::Stop) => break Ok(()),
            Err(err) => break Err(err),
        };
        accept(host, users, &mut live, &mut noted, client);
    };
    host.stopping();
    for served in &live {
        host.disconnect(&served.client);
    }
    let deadline = Instant::now() + STOP_WAIT;
    for served in &live {
        let left = deadline.saturating_duration_since(Instant::now());
        if !host.ended_within(&served.injector, left) {
            host.kill(&served.injector);
        }
    }
    result
}

/// Check `client` and give it an injector, in place of the one its session may have.
fn accept<H: Host>(
    host: &mut H,
    users: &[String],
    live: &mut Vec<Served<H::Client, H::Injector>>,
    noted: &mut Noted,
    client: H::Client,
) {
    let session = match admit(host, users, &client) {
        Ok(session) => session,
        Err(why) => {
            noted.once(host, &Entry::ClientRefused(why));
            return;
        }
    };
    // There is one Synk per session: a second connection means that it gave up on the first.
    if let Some(at) = live.iter().position(|served| served.session == session) {
        let old = live.swap_remove(at);
        host.disconnect(&old.client);
        if !host.ended_within(&old.injector, REPLACED_WAIT) {
            host.kill(&old.injector);
        }
    }
    match host.start_injector(&client, session) {
        Ok(injector) => live.push(Served {
            session,
            client,
            injector,
        }),
        Err(error) => noted.once(
            host,
            &Entry::Failed {
                what: "The injector could not be started",
                error,
            },
        ),
    }
}

/// The session to serve `client` in, or why it is refused. The user must be one the helper is
/// turned on for, and the one logged on to the session: a program started as another user must not
/// reach the desktop it was started on.
fn admit<H: Host>(host: &mut H, users: &[String], client: &H::Client) -> Result<u32, String> {
    let Identity { user, session } = host
        .identify(client)
        .map_err(|err| format!("Windows does not say who runs it ({err})"))?;
    if session == 0 {
        return Err("it does not run in a user's session".into());
    }
    if !users.contains(&user) {
        return Err(format!("the helper is not turned on for its user, {user}"));
    }
    let owner = host
        .session_user(session)
        .map_err(|err| format!("nobody is logged on to its session, {session} ({err})"))?;
    if owner != user {
        return Err(format!("its user, {user}, is not the one of its session"));
    }
    Ok(session)
}
