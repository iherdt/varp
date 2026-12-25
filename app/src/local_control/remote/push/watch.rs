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
//!
//! What was due and did not get out, because the relay was not reached, is due
//! again a little later ([`Watch::again`]), for as long as it is so. Whether the
//! person is there is asked anew then. So every phone has a [`Watch`] of its own:
//! one that heard of it is not told twice because another one did not.

use std::collections::HashMap;

/// Milliseconds.
pub(super) const ASK_SETTLES: u64 = 10_000;
pub(super) const DONE_SETTLES: u64 = 5_000;

/// What did not get out is tried again for this long at most.
pub(super) const OWED_MOST: u64 = 6 * 3_600_000;

/// For how long it is left alone after a try, when the first one was `ago`: only until the next
/// look at first, for a line that is away for a moment, and never for more than a minute.
pub(super) fn pause(ago: u64) -> u64 {
    (ago / 4).clamp(5_000, 60_000)
}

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

impl Due {
    pub(super) fn session(&self) -> &str {
        match self {
            Self::Ask { session } | Self::Done { session, .. } => session,
        }
    }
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
    /// What was due did not get out: when that was first known, and when it is tried again.
    owed: Option<(u64, u64)>,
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
                        owed: None,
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
                track.owed = None;
            }
            if track.owed.is_some_and(|(_, next)| now < next) {
                continue;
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

    /// `due` did not get out. It is due again after a pause ([`pause`]), for as long as the agent
    /// does nothing else, and for [`OWED_MOST`] at most.
    pub(super) fn again(&mut self, due: &Due, now: u64) {
        let Some(track) = self.tracks.get_mut(due.session()) else {
            return;
        };
        let (first, _) = track.owed.unwrap_or((now, now));
        let ago = now.saturating_sub(first);
        if ago >= OWED_MOST {
            return;
        }
        match (due, &mut track.asking) {
            (Due::Ask { .. }, Some((_, told))) => *told = false,
            // It has settled already. A turn that ended after it takes its place.
            (Due::Done { worked, .. }, None) if track.doing == Doing::Idle => {
                track.finished.get_or_insert((0, *worked));
            }
            _ => return,
        }
        track.owed = Some((first, now + pause(ago)));
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
