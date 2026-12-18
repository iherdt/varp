//! When a notification is due: the rules, apart from everything they are
//! applied to.
//!
//! Every few seconds the sessions of this Mac are looked at, and [`Watch`] is
//! told what each one does. It answers with what is worth telling a phone:
//!
//! - **An agent asks**, once it has asked for [`ASK_SETTLES`]: a question that
//!   is answered at once was seen by the person who answered it.
//! - **An agent has finished**, once it has been idle for [`DONE_SETTLES`]
//!   after working: an agent that goes straight on with the next message has
//!   not finished.
//!
//! Nothing is due while the person is at the Mac (`away` is false). A question
//! that was held back for that is due as soon as they are away, if the agent
//! still asks. An agent that finished while they were there is not told
//! later: they were there.
//!
//! A session is told about from the second look on. What it was doing when it
//! was first seen is where it starts: nobody is told that an agent asks which
//! has been asking since before the app ran.

use std::collections::HashMap;

/// Milliseconds.
pub(super) const ASK_SETTLES: u64 = 10_000;
pub(super) const DONE_SETTLES: u64 = 5_000;

/// What an agent does, as far as a notification cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Doing {
    Working,
    Idle,
    Asking,
}

impl Doing {
    /// From the word of the tab list (`shown::Place::status`).
    pub(super) fn of(status: &str) -> Option<Self> {
        match status {
            "busy" => Some(Self::Working),
            "idle" => Some(Self::Idle),
            "waiting" => Some(Self::Asking),
            _ => None,
        }
    }
}

/// Something worth telling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Due {
    Ask {
        session: String,
    },
    Done {
        session: String,
        /// For how long it had been working, in seconds.
        worked: u64,
    },
}

#[derive(Debug)]
struct Track {
    doing: Doing,
    /// Since when it has been at the turn it is in. None while idle.
    working_since: Option<u64>,
    /// Since when it asks, and whether that was told.
    asking: Option<(u64, bool)>,
    /// A turn that ended and is not told yet: when, and how long it took.
    finished: Option<(u64, u64)>,
}

/// The sessions that are followed, by a key that tells them apart.
#[derive(Debug, Default)]
pub(super) struct Watch {
    tracks: HashMap<String, Track>,
}

impl Watch {
    /// One look. `seen` has every session that runs, with what it does (None
    /// when that is not known) and since when (0 when not known). `now` and
    /// the times are milliseconds since 1970. `away` says whether nobody is
    /// there; it is asked only when something would be due, and at most once.
    pub(super) fn step(
        &mut self,
        now: u64,
        seen: &[(String, Option<Doing>, u64)],
        away: impl FnOnce() -> bool,
    ) -> Vec<Due> {
        let mut asked = None;
        let mut away = Some(away);
        let mut away = move || *asked.get_or_insert_with(|| away.take().is_some_and(|away| away()));
        self.tracks
            .retain(|key, _| seen.iter().any(|(session, _, _)| session == key));
        let mut due = Vec::new();
        for (session, doing, since) in seen {
            let Some(doing) = *doing else {
                continue;
            };
            let since = Some(*since).filter(|since| *since > 0 && *since <= now);
            let track = match self.tracks.get_mut(session) {
                Some(track) => track,
                None => {
                    // First seen: it starts where it is.
                    let working = matches!(doing, Doing::Working | Doing::Asking);
                    let track = Track {
                        doing,
                        working_since: working.then(|| since.unwrap_or(now)),
                        asking: (doing == Doing::Asking).then_some((now, true)),
                        finished: None,
                    };
                    self.tracks.insert(session.clone(), track);
                    continue;
                }
            };
            if doing != track.doing {
                match doing {
                    Doing::Working => {
                        track.working_since.get_or_insert(now);
                        track.asking = None;
                        track.finished = None;
                    }
                    Doing::Asking => {
                        track.working_since.get_or_insert(now);
                        track.asking = Some((now, false));
                        track.finished = None;
                    }
                    Doing::Idle => {
                        track.asking = None;
                        if let Some(begun) = track.working_since.take() {
                            track.finished = Some((now, now.saturating_sub(begun) / 1000));
                        }
                    }
                }
                track.doing = doing;
            }
            if let Some((since, told)) = &mut track.asking
                && !*told
                && now.saturating_sub(*since) >= ASK_SETTLES
                && away()
            {
                *told = true;
                due.push(Due::Ask {
                    session: session.clone(),
                });
            }
            if let Some((at, worked)) = track.finished
                && now.saturating_sub(at) >= DONE_SETTLES
            {
                track.finished = None;
                if away() {
                    due.push(Due::Done {
                        session: session.clone(),
                        worked,
                    });
                }
            }
        }
        due
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
