//! Synk's side of the admin helper (`crates/synk-helper`), the optional service that passes the
//! phone's input on to administrator windows and UAC prompts.

pub(crate) mod link;

use std::time::{Duration, Instant};

use tracing::warn;

pub(crate) use link::{HelperLink, HelperSystem, Row};

/// Store builds come without the helper: no switch, no link, and no look at whether one is
/// installed.
pub(crate) const AVAILABLE: bool = !cfg!(feature = "store");

/// The revision of the helper installed for the user `user` (a SID), `None` when it is not.
pub(crate) fn installed_revision(user: &str) -> Option<u32> {
    if !AVAILABLE {
        return None;
    }
    let state = synk_helper::state::read().unwrap_or_else(|err| {
        warn!(error = %err, "could not read whether the admin helper is installed");
        None
    })?;
    state
        .users
        .iter()
        .any(|listed| listed.eq_ignore_ascii_case(user))
        .then_some(state.revision)
}

/// How long the injector must go on refusing before that counts as a block: while a UAC prompt
/// opens it refuses for a moment, and accepts once the prompt is in front.
const HELPER_REFUSED_FOR: Duration = Duration::from_secs(2);

/// A refusal older than this says nothing about now.
const REFUSAL_AGE: Duration = Duration::from_secs(30);

/// How the link to the injector stands.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum LinkState {
    /// No link; input goes to `SendInput`.
    #[default]
    Down,
    /// The first attempt after a session starts, remote input is switched on or the helper is
    /// installed: the link may be up in a moment.
    Starting,
    Up,
}

/// The run of batches the injector refused since it last accepted one, without a silence of
/// `REFUSAL_AGE` between two of them: when the first and the last
/// of them were refused. What `SendInput` made of them afterwards does not matter, because it
/// reports success for input that an administrator window never gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Refusals {
    pub first: Instant,
    pub last: Instant,
}

/// What the notices need to know about the link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LinkView {
    pub state: LinkState,
    pub refusals: Option<Refusals>,
}

impl LinkView {
    /// Whether the injector really keeps input out at `now`. `locked_at` is when the PC was last
    /// seen locked: what was refused until then was the lock. A refusal followed by silence never
    /// counts, however long the silence, because only another refusal soon after makes the run
    /// longer.
    pub(crate) fn refuses(self, locked_at: Option<Instant>, now: Instant) -> bool {
        self.refusals.is_some_and(|Refusals { first, last }| {
            let first = locked_at.map_or(first, |at| first.max(at));
            last.saturating_duration_since(first) >= HELPER_REFUSED_FOR
                && now.saturating_duration_since(last) < REFUSAL_AGE
        })
    }
}
