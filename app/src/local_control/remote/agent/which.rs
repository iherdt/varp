//! Which agent a pane shows. Asked here and nowhere else: for what the agent says of itself, for its
//! conversation and for the list of tabs alike.
//!
//! Its process decides, found from the pane down (through tmux and the like, see `keeper`). What an
//! agent draws on its screen is never needed for that: another version or theme draws other lines.

//!
//! A session of another machine has no process here, only the connection the pane shows it
//! through, and the name in the border of its prompt says which of that machine's sessions it
//! is. That border is not always drawn: a question, `/mcp` or `/rewind` take its place. So the
//! session a pane showed last is kept here ([`runs_far`]) for as long as the pane is connected
//! by the same process and that session still runs over there. Not seeing the name says nothing.
//! For a pane that is looked at for the first time while its session asks, the command that
//! connects it says which one it is, where it names the tmux session over there ([`attached_to`]).
//!
//! What is kept that way is enough to show the session, and not enough to type into it for a
//! client that means this very session ([`FarSession::named`]): the pane may have left it without
//! leaving the connection (the tmux over there was detached, or shows another session that asks).
//! Where the session runs in a tmux, the far machine says whether a client shows its pane
//! (`Record::on_client`), and a session no client shows is not what the pane shows.

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::super::far::{self, Route};
use super::super::keeper::{Look, Seen};
use super::super::sessions::{self, Record};
use super::{codex, live};

/// An agent on this computer.
pub(in super::super) enum Runs {
    /// One that reports itself, whatever it is.
    Live(Box<live::Report>),
    Codex(codex::Running),
    Claude(Box<Record>),
}

/// The agent in the pane with this shell. An agent that reports itself comes first: it knows best.
pub(in super::super) fn runs_here(
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    reports: &[live::Report],
) -> Option<Runs> {
    if let Some(report) = live::in_pane(look, shell, seen, reports) {
        return Some(Runs::Live(Box::new(report)));
    }
    if let Some(running) = codex::running(look, shell, seen) {
        return Some(Runs::Codex(running));
    }
    sessions::resolve(look, shell, seen).map(|record| Runs::Claude(Box::new(record)))
}

/// A session of another machine that a pane shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct FarSession {
    pub record: Record,
    /// The road to its machine.
    pub route: Route,
    /// The name on the screen says now that it is this one. `false` when it is only known from
    /// before: enough to show it, and not enough to type into it for a client that means this
    /// very session (`agent.do` with `expect`).
    pub named: bool,
    /// How long ago its machine last said that it runs. Nothing, when it just did.
    pub unseen: Duration,
}

/// What a pane that is connected to another machine shows of that machine.
#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum Far {
    /// This session.
    Shows(Box<FarSession>),
    /// No session.
    Nothing,
    /// Not known just now: the machine does not answer, or a keeper on the way (a tmux) does not
    /// say what it shows. With the session the pane showed last, when it showed one.
    Silent(Option<Box<FarSession>>),
}

/// For how long a session whose machine does not confirm it is shown as it was last.
const UNSEEN_AFTER: Duration = Duration::from_secs(180);

/// What a client is told about a session that its machine has not confirmed for this long:
/// nothing at first, and from three minutes on the seconds, in whole minutes (what is told
/// changes once a minute, not with every look). Not known is not gone, so the session stays;
/// but it is no longer said to be at work.
pub(in super::super) fn unseen_said(unseen: Duration) -> Option<u64> {
    (unseen >= UNSEEN_AFTER).then(|| unseen.as_secs() / 60 * 60)
}

/// The session of another machine that a pane showed last, and how the pane was connected then.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    route: Route,
    /// The `ssh` or `mosh-client` in the pane.
    by: u32,
    record: Record,
    /// When a list of its machine last had it.
    seen: Instant,
    /// The lists in a row since then that did not have it, and when the first of them came.
    misses: u32,
    missed_since: Option<Instant>,
}

/// A session is forgotten when this many lists in a row did not have it, over at least this
/// long. One list says little: a record is read while it is written anew, a conversation moves
/// to the background and back.
const FAR_MISSES: u32 = 3;
const FAR_MISSED_FOR: Duration = Duration::from_secs(10);

/// What the panes showed last, by the shell of each.
type Memory = BTreeMap<u32, Kept>;

static KEPT: Mutex<Memory> = Mutex::new(BTreeMap::new());

/// What one list of a far machine's running sessions says about a pane.
#[derive(Debug, PartialEq, Eq)]
enum Says {
    /// The name on the screen is the name of exactly this session.
    Named(Record),
    /// Nothing on the screen says which session it is, and the one from before runs: this is
    /// it, as it is now.
    Kept(Record),
    /// The one from before runs, in a tmux none of whose clients shows it: the pane has left it
    /// (the tmux was detached, or shows something else). It may come back.
    Left(Record),
    /// There was none before, or it is not among the running ones.
    Nothing,
}

/// What a list says about the pane. `before` is the session it showed last over the same
/// connection, `named` the name in the border of the prompt on its screen, when one is drawn
/// there.
///
/// A name that exactly one running session carries says which one it is, also when that is
/// another one than before. Anything else on the screen says nothing: no name (a question hides
/// the border), a name no running session carries (a border further up, left by a session that
/// has ended), a name that several carry. Then the session from before stays, for as long as it
/// runs and its tmux does not say that no client shows it.
fn said_now(before: Option<&Record>, named: Option<&str>, records: &[Record]) -> Says {
    // The one from before, as it is now.
    let still = || {
        let before = before?;
        let same = |record: &&Record| record.session == before.session;
        // A conversation that went on under a new id in the same process is still it.
        let goes_on = |record: &&Record| record.pid == before.pid && record.name == before.name;
        records
            .iter()
            .find(same)
            .or_else(|| records.iter().find(goes_on))
    };
    let kept = |record: Option<&Record>| match record {
        Some(record) if record.on_client == Some(false) => Says::Left(record.clone()),
        Some(record) => Says::Kept(record.clone()),
        None => Says::Nothing,
    };
    let mut of_name = records
        .iter()
        .filter(|record| named.is_some_and(|name| !name.is_empty() && record.name == name));
    match (of_name.next(), of_name.next()) {
        (Some(record), None) => Says::Named(record.clone()),
        // Several of that name: the name does not say which. The one from before, if it is one
        // of them.
        (Some(_), Some(_)) => kept(still().filter(|record| Some(record.name.as_str()) == named)),
        (None, _) => kept(still()),
    }
}

/// The session that a pane was connected for, by the command line of the `ssh` or `mosh-client`
/// in it: where that says `tmux attach -t NAME`, the one that runs in the tmux session NAME and
/// that a client of that tmux shows now. `None` where it says something else (a command of
/// somebody's own), or where that is none or more than one.
fn attached_to(args: &str, records: &[Record]) -> Option<Record> {
    let mut words = args.split_whitespace();
    words.find(|word| word.rsplit('/').next() == Some("tmux"))?;
    words.find(|word| *word == "-t")?;
    let target = words.next()?;
    let name = target.strip_prefix('=').unwrap_or(target);
    let is_in_it = |record: &&Record| {
        let pane = record.tmux.strip_prefix(name);
        record.on_client == Some(true) && pane.is_some_and(|pane| pane.starts_with(':'))
    };
    let mut shown = records.iter().filter(is_in_it);
    match (shown.next(), shown.next()) {
        (Some(record), None) => Some(record.clone()),
        _ => None,
    }
}

/// What follows from a list for the pane: what is kept of it from now on, and what it shows.
fn settled(
    before: Option<Kept>,
    said: Says,
    route: &Route,
    by: u32,
    now: Instant,
) -> (Option<Kept>, Far) {
    let fresh = |record: Record| Kept {
        route: route.clone(),
        by,
        record,
        seen: now,
        misses: 0,
        missed_since: None,
    };
    let shows = |record: Record, named: bool, unseen: Duration| {
        Far::Shows(Box::new(FarSession {
            record,
            route: route.clone(),
            named,
            unseen,
        }))
    };
    match said {
        Says::Named(record) => {
            let far = shows(record.clone(), true, Duration::ZERO);
            (Some(fresh(record)), far)
        }
        Says::Kept(record) => {
            let far = shows(record.clone(), false, Duration::ZERO);
            (Some(fresh(record)), far)
        }
        // Not shown now, and not forgotten: when a client shows it again, it is known again.
        Says::Left(record) => (Some(fresh(record)), Far::Nothing),
        Says::Nothing => {
            let Some(mut kept) = before else {
                return (None, Far::Nothing);
            };
            kept.misses = kept.misses.saturating_add(1);
            let since = *kept.missed_since.get_or_insert(now);
            let long = now.saturating_duration_since(since) >= FAR_MISSED_FOR;
            if kept.misses >= FAR_MISSES && long {
                return (None, Far::Nothing);
            }
            // Not known is not gone: one list without it is not the end of it.
            let unseen = now.saturating_duration_since(kept.seen);
            let far = shows(kept.record.clone(), false, unseen);
            (Some(kept), far)
        }
    }
}

/// The session of another machine that the pane with this shell shows. `ask` gives the sessions
/// that run on the machine at the end of a road, `None` when the machine does not answer; it is
/// called once at most, and nothing is held meanwhile.
pub(in super::super) fn runs_far(
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    ask: impl FnOnce(&Route) -> Option<Vec<Record>>,
) -> Far {
    runs_far_with(&KEPT, look, shell, seen, Instant::now(), ask)
}

fn runs_far_with(
    kept: &Mutex<Memory>,
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    now: Instant,
    ask: impl FnOnce(&Route) -> Option<Vec<Record>>,
) -> Far {
    let Some(shell) = shell else {
        return Far::Nothing;
    };
    let put = |next: Option<Kept>| {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        match next {
            Some(next) => kept.insert(shell, next),
            None => kept.remove(&shell),
        };
    };
    let before = {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        // A pane whose shell has ended shows nothing any more.
        kept.retain(|pane, _| look.processes.contains_key(pane));
        kept.get(&shell).cloned()
    };
    // What was shown last, for when nothing can be asked: as it was known then.
    let last = |kept: Kept| {
        Box::new(FarSession {
            unseen: now.saturating_duration_since(kept.seen),
            record: kept.record,
            route: kept.route,
            named: false,
        })
    };
    let Some((route, by)) = far::connection(look, shell, seen) else {
        // No connection is found in the pane. Where a keeper on the way does not say what it
        // shows, that is not known. Otherwise the pane has left the other machine: it is at a
        // shell of this computer again, or shows something else.
        if look.silent_in(shell, seen).is_some() {
            return Far::Silent(before.map(last));
        }
        put(None);
        return Far::Nothing;
    };
    // What was kept counts for as long as the same process connects the pane.
    let before = before.filter(|kept| kept.route == route && kept.by == by);
    let Some(records) = ask(&route) else {
        return Far::Silent(before.map(last));
    };
    let was = before.as_ref().map(|kept| &kept.record);
    let said = match said_now(was, seen.named.as_deref(), &records) {
        // Nothing is known of the pane from before (the app or the connection is new), and no name
        // on its screen says which session it is, as while that one asks. What the connection says
        // counts like what is known from before.
        Says::Nothing if was.is_none() => look
            .args(by)
            .and_then(|args| attached_to(&args, &records))
            .map_or(Says::Nothing, Says::Kept),
        said => said,
    };
    let (next, far) = settled(before, said, &route, by, now);
    put(next);
    far
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn record(pid: u32, session: &str, name: &str) -> Record {
        sessions::record(&json!({ "pid": pid, "sessionId": session, "name": name })).unwrap()
    }

    /// As a far machine lists it: in a tmux, with whether a client shows its pane.
    fn in_tmux(mut record: Record, on_client: Option<bool>) -> Record {
        record.tmux = format!("{}:@{}.%{}", record.name, record.pid, record.pid);
        record.on_client = on_client;
        record
    }

    fn named(name: &str) -> Seen {
        Seen {
            title: String::new(),
            named: Some(name.to_owned()),
        }
    }

    #[test]
    fn the_name_on_the_screen_says_which_far_session_it_is() {
        let (fern, pine) = (record(10, "fern", "FERN"), record(11, "pine", "PINE"));
        let all = [fern.clone(), pine.clone()];
        assert_eq!(
            said_now(None, Some("FERN"), &all),
            Says::Named(fern.clone())
        );
        // Another name later: the pane shows another session now.
        assert_eq!(said_now(Some(&fern), Some("PINE"), &all), Says::Named(pine));
        // Nothing was shown before and nothing says what is shown now.
        assert_eq!(said_now(None, None, &all), Says::Nothing);
        assert_eq!(said_now(None, Some("MAPLE"), &all), Says::Nothing);
        assert_eq!(said_now(None, Some(""), &all), Says::Nothing);
    }

    /// The bug this is for: while Claude Code asks, the border with the name is not drawn.
    #[test]
    fn a_far_session_stays_while_its_name_is_hidden() {
        let (fern, pine) = (record(10, "fern", "FERN"), record(11, "pine", "PINE"));
        let all = [fern.clone(), pine.clone()];
        assert_eq!(said_now(Some(&fern), None, &all), Says::Kept(fern.clone()));
        // A border further up, left by a session that has ended, names none that runs.
        assert_eq!(
            said_now(Some(&fern), Some("MAPLE"), &all),
            Says::Kept(fern.clone())
        );
        // What the session does now comes along.
        let mut busy = fern.clone();
        busy.status = "busy".to_owned();
        let now = [busy.clone(), pine.clone()];
        assert_eq!(said_now(Some(&fern), None, &now), Says::Kept(busy));
        // The conversation went on under a new id in the same process.
        let cleared = record(10, "fern-2", "FERN");
        let now = [cleared.clone(), pine.clone()];
        assert_eq!(said_now(Some(&fern), None, &now), Says::Kept(cleared));
        // This list does not have it, whatever the screen still shows.
        assert_eq!(said_now(Some(&fern), None, &[pine.clone()]), Says::Nothing);
        assert_eq!(said_now(Some(&fern), Some("FERN"), &[pine]), Says::Nothing);
    }

    #[test]
    fn two_far_sessions_of_one_name() {
        let (one, two) = (record(10, "one", "FERN"), record(11, "two", "FERN"));
        let all = [one.clone(), two.clone()];
        // The name alone does not say which.
        assert_eq!(said_now(None, Some("FERN"), &all), Says::Nothing);
        // The one the pane showed before does.
        assert_eq!(
            said_now(Some(&two), Some("FERN"), &all),
            Says::Kept(two.clone())
        );
        assert_eq!(said_now(Some(&two), None, &all), Says::Kept(two));
        // One that was shown under another name is not one of them.
        let pine = record(12, "pine", "PINE");
        let all = [one.clone(), pine.clone()];
        assert_eq!(said_now(Some(&pine), Some("FERN"), &all), Says::Named(one));
    }

    /// The pane left the session and not the connection: the tmux over there was detached, or
    /// its client shows another session now, one that asks and so draws no name. The session
    /// from before still runs. Its tmux says that no client shows it.
    #[test]
    fn a_far_session_that_no_client_shows_is_not_what_the_pane_shows() {
        let fern = in_tmux(record(10, "fern", "FERN"), Some(true));
        let pine = in_tmux(record(11, "pine", "PINE"), Some(false));
        let shown = [fern.clone(), pine.clone()];
        assert_eq!(
            said_now(Some(&fern), None, &shown),
            Says::Kept(fern.clone())
        );
        // Detached, or switched to PINE: no client shows FERN.
        let left = in_tmux(fern.clone(), Some(false));
        let detached = [left.clone(), pine.clone()];
        assert_eq!(
            said_now(Some(&fern), None, &detached),
            Says::Left(left.clone())
        );
        let switched = [left.clone(), in_tmux(pine.clone(), Some(true))];
        assert_eq!(said_now(Some(&fern), None, &switched), Says::Left(left));
        // Its tmux did not say (or it runs in none): what was known before stands, and is
        // not enough to type into it (`FarSession::named`).
        let unknown = in_tmux(fern.clone(), None);
        assert_eq!(
            said_now(Some(&fern), None, &[unknown.clone()]),
            Says::Kept(unknown)
        );
        // A name on the screen is a name on the screen.
        let named = said_now(Some(&fern), Some("PINE"), &switched);
        assert_eq!(named, Says::Named(in_tmux(pine, Some(true))));
    }

    /// A pane with an `ssh` in it, by the process number of that `ssh`.
    fn connected(ssh: u32) -> Look {
        let listing = format!(
            "200 100 Ss ttys001 -zsh
             {ssh} 200 S+ ttys001 /usr/bin/ssh
             300 100 Ss ttys002 -zsh"
        );
        Look::written(&listing, Vec::new()).with_args(&[(ssh, "ssh me@mini")])
    }

    #[test]
    fn what_a_pane_showed_is_kept_while_it_is_connected_the_same_way() {
        let kept = Mutex::new(Memory::new());
        let (fern, pine) = (record(10, "fern", "FERN"), record(11, "pine", "PINE"));
        let all = vec![fern.clone(), pine.clone()];
        let look = connected(210);
        let route = far::route(&look, 200, &Seen::default()).expect("an ssh runs in the pane");
        let start = Instant::now();
        let after = |seconds: u64| start + Duration::from_secs(seconds);
        let session = |record: &Record, named: bool, unseen: u64| {
            Box::new(FarSession {
                record: record.clone(),
                route: route.clone(),
                named,
                unseen: Duration::from_secs(unseen),
            })
        };
        let far = |look: &Look, seen: &Seen, at: u64, records: Option<Vec<Record>>| {
            runs_far_with(&kept, look, Some(200), seen, after(at), |_| records)
        };
        let hidden = Seen::default();

        // Nothing is known of a pane whose screen names no session.
        assert_eq!(far(&look, &hidden, 0, Some(all.clone())), Far::Nothing);
        assert_eq!(
            far(&look, &named("FERN"), 1, Some(all.clone())),
            Far::Shows(session(&fern, true, 0))
        );
        // It asks: the border is gone, the session is not. Known from before only.
        assert_eq!(
            far(&look, &hidden, 2, Some(all.clone())),
            Far::Shows(session(&fern, false, 0))
        );
        // The machine does not answer: not known, with what was shown last and since when.
        assert_eq!(
            far(&look, &hidden, 42, None),
            Far::Silent(Some(session(&fern, false, 40)))
        );
        assert_eq!(
            far(&look, &hidden, 43, Some(all.clone())),
            Far::Shows(session(&fern, false, 0))
        );
        // Another name: another session, and that one is kept from now on.
        assert_eq!(
            far(&look, &named("PINE"), 44, Some(all.clone())),
            Far::Shows(session(&pine, true, 0))
        );
        assert_eq!(
            far(&look, &hidden, 45, Some(all.clone())),
            Far::Shows(session(&pine, false, 0))
        );

        // Another `ssh` in the same pane is another connection: what the one before showed
        // says nothing about it.
        let again = connected(220);
        assert_eq!(far(&again, &hidden, 46, Some(all.clone())), Far::Nothing);
        assert_eq!(far(&again, &hidden, 47, None), Far::Silent(None));

        // Back at the shell of this computer: forgotten.
        let shows_fern = Far::Shows(session(&fern, true, 0));
        assert_eq!(
            far(&look, &named("FERN"), 48, Some(all.clone())),
            shows_fern
        );
        let at_the_shell = Look::written("200 100 Ss ttys001 -zsh", Vec::new());
        assert_eq!(
            far(&at_the_shell, &hidden, 49, Some(all.clone())),
            Far::Nothing
        );
        assert_eq!(far(&look, &hidden, 50, Some(all.clone())), Far::Nothing);

        // The pane is gone: what it showed goes with it.
        assert_eq!(
            far(&look, &named("FERN"), 51, Some(all.clone())),
            shows_fern
        );
        let closed = Look::written("300 100 Ss ttys002 -zsh", Vec::new());
        let other = runs_far_with(&kept, &closed, Some(300), &hidden, after(52), |_| {
            Some(all.clone())
        });
        assert_eq!(other, Far::Nothing);
        assert!(kept.lock().unwrap().is_empty());
        // And a pane without a shell shows nothing far.
        let none = runs_far_with(&kept, &look, None, &named("FERN"), after(53), |_| {
            Some(all.clone())
        });
        assert_eq!(none, Far::Nothing);
    }

    /// One list without the session is not the end of it: a record is read while it is
    /// written anew. Three lists in a row over ten seconds are.
    #[test]
    fn a_far_session_is_forgotten_only_after_some_lists_without_it() {
        let kept = Mutex::new(Memory::new());
        let (fern, pine) = (record(10, "fern", "FERN"), record(11, "pine", "PINE"));
        let all = vec![fern.clone(), pine.clone()];
        let without = vec![pine.clone()];
        let look = connected(210);
        let route = far::route(&look, 200, &Seen::default()).expect("an ssh runs in the pane");
        let start = Instant::now();
        let far = |seen: &Seen, at: u64, records: &[Record]| {
            let now = start + Duration::from_secs(at);
            runs_far_with(&kept, &look, Some(200), seen, now, |_| {
                Some(records.to_vec())
            })
        };
        let still = |unseen: u64| {
            Far::Shows(Box::new(FarSession {
                record: fern.clone(),
                route: route.clone(),
                named: false,
                unseen: Duration::from_secs(unseen),
            }))
        };
        let hidden = Seen::default();
        assert!(matches!(far(&named("FERN"), 0, &all), Far::Shows(_)));
        // One list without it, and then it is there again: nothing happened.
        assert_eq!(far(&hidden, 1, &without), still(1));
        assert_eq!(far(&hidden, 2, &all), still(0));
        // Three lists in a row, but within a moment (three looks at one answer).
        assert_eq!(far(&hidden, 3, &without), still(1));
        assert_eq!(far(&hidden, 3, &without), still(1));
        assert_eq!(far(&hidden, 4, &without), still(2));
        assert_eq!(far(&hidden, 12, &without), still(10));
        // Ten seconds after the first of them: it has ended over there.
        assert_eq!(far(&hidden, 13, &without), Far::Nothing);
        assert!(kept.lock().unwrap().is_empty());
        // And it does not come back by itself: its name has to be seen again.
        assert_eq!(far(&hidden, 14, &all), Far::Nothing);
    }

    /// A session that no client of its tmux shows is not shown, and is known again when a
    /// client shows it again.
    #[test]
    fn a_far_session_that_was_left_is_known_again_when_it_is_shown_again() {
        let kept = Mutex::new(Memory::new());
        let fern = in_tmux(record(10, "fern", "FERN"), Some(true));
        let left = in_tmux(fern.clone(), Some(false));
        let look = connected(210);
        let start = Instant::now();
        let far = |seen: &Seen, at: u64, records: &[Record]| {
            let now = start + Duration::from_secs(at);
            runs_far_with(&kept, &look, Some(200), seen, now, |_| {
                Some(records.to_vec())
            })
        };
        let hidden = Seen::default();
        let shown = |far: Far| match far {
            Far::Shows(session) => Some((session.record.session.clone(), session.named)),
            _ => None,
        };
        let fern_named = Some(("fern".to_owned(), true));
        let fern_kept = Some(("fern".to_owned(), false));
        assert_eq!(shown(far(&named("FERN"), 0, &[fern.clone()])), fern_named);
        assert_eq!(shown(far(&hidden, 1, &[fern.clone()])), fern_kept);
        // The tmux over there is detached, for however long.
        assert_eq!(far(&hidden, 2, &[left.clone()]), Far::Nothing);
        assert_eq!(far(&hidden, 600, &[left.clone()]), Far::Nothing);
        // Attached again, to FERN, which still asks.
        assert_eq!(shown(far(&hidden, 601, &[fern.clone()])), fern_kept);
    }

    /// The app has just been started, or the pane connected, and the session in it asks: no name
    /// is drawn, and there is none from before. The command that connects the pane has it.
    #[test]
    fn a_far_session_that_asks_at_the_first_look_is_known_by_the_connection() {
        let line = "mosh-client -# --ssh=ssh -o HostName=100.64.0.7 --server=/opt/homebrew/bin/mosh-server \
                    me@mini -- /opt/homebrew/bin/tmux attach -d -t FERN | 100.64.0.7 60020";
        let listing = "200 100 Ss ttys001 -zsh
             210 200 S+ ttys001 /opt/homebrew/bin/mosh-client";
        let look = Look::written(listing, Vec::new()).with_args(&[(210, line)]);
        let kept = Mutex::new(Memory::new());
        let shown = |seen: &Seen, records: &[Record]| {
            let ask = |_: &Route| Some(records.to_vec());
            match runs_far_with(&kept, &look, Some(200), seen, Instant::now(), ask) {
                Far::Shows(session) => Some((session.record.session.clone(), session.named)),
                _ => None,
            }
        };
        let hidden = Seen::default();
        let fern = in_tmux(record(10, "fern", "FERN"), Some(true));
        let pine = in_tmux(record(11, "pine", "PINE"), Some(true));

        // No client shows it now, or it is not known: the pane may show anything.
        for on_client in [Some(false), None] {
            let left = in_tmux(fern.clone(), on_client);
            assert_eq!(shown(&hidden, &[left, pine.clone()]), None);
        }
        // Two sessions in that tmux session: the command does not say which.
        let mut second = in_tmux(record(12, "second", "MAPLE"), Some(true));
        second.tmux = "FERN:@12.%12".to_owned();
        assert_eq!(shown(&hidden, &[fern.clone(), second]), None);
        // The one, and only as one that is known from before.
        let all = [fern, pine];
        assert_eq!(shown(&hidden, &all), Some(("fern".to_owned(), false)));
        assert_eq!(shown(&named("FERN"), &all), Some(("fern".to_owned(), true)));

        let found = |line: &str| attached_to(line, &all).map(|record| record.session);
        let fern = Some("fern".to_owned());
        assert_eq!(found("ssh -t me@mini tmux attach -t FERN"), fern);
        assert_eq!(found("ssh me@mini /usr/bin/tmux attach -t =FERN -d"), fern);
        for other in [
            "ssh me@mini",
            "ssh -t FERN",
            "ssh me@mini tmux attach",
            "ssh me@mini tmux attach -t",
            "ssh me@mini tmux attach -t FER",
            "ssh -t me@mini wk FERN",
        ] {
            assert_eq!(found(other), None, "{other}");
        }
    }

    #[test]
    fn a_session_that_is_not_confirmed_is_said_to_be_unseen_after_a_while() {
        assert_eq!(unseen_said(Duration::ZERO), None);
        assert_eq!(unseen_said(Duration::from_secs(179)), None);
        assert_eq!(unseen_said(Duration::from_secs(180)), Some(180));
        // In whole minutes: what is told changes once a minute.
        assert_eq!(unseen_said(Duration::from_secs(239)), Some(180));
        assert_eq!(unseen_said(Duration::from_secs(3_601)), Some(3_600));
    }
}
