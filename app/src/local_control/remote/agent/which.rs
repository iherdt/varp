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

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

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

/// What a pane that is connected to another machine shows of that machine.
#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum Far {
    /// This session, of the machine at the end of that road.
    Shows(Box<Record>, Route),
    /// No session.
    Nothing,
    /// Not known just now: the machine does not answer, or a keeper on the way (a tmux) does not
    /// say what it shows. With the session the pane showed last, when it showed one.
    Silent(Option<(Box<Record>, Route)>),
}

/// The session of another machine that a pane showed last, and how the pane was connected then.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    route: Route,
    /// The `ssh` or `mosh-client` in the pane.
    by: u32,
    record: Record,
}

/// What the panes showed last, by the shell of each.
type Memory = BTreeMap<u32, Kept>;

static KEPT: Mutex<Memory> = Mutex::new(BTreeMap::new());

/// The session a pane shows now, of the sessions that run on the machine it is connected to.
/// `before` is the one it showed last over the same connection, `named` the name in the border
/// of the prompt on its screen, when one is drawn there.
///
/// A name that exactly one running session carries says which one it is, also when that is
/// another one than before. Anything else on the screen says nothing: no name (a question hides
/// the border), a name no running session carries (a border further up, left by a session that
/// has ended), a name that several carry. Then the session from before stays, for as long as it
/// runs.
fn shown_now(before: Option<&Record>, named: Option<&str>, records: &[Record]) -> Option<Record> {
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
    let mut of_name = records
        .iter()
        .filter(|record| named.is_some_and(|name| !name.is_empty() && record.name == name));
    match (of_name.next(), of_name.next()) {
        (Some(record), None) => Some(record.clone()),
        // Several of that name: the name does not say which. The one from before, if it is one
        // of them.
        (Some(_), Some(_)) => still()
            .filter(|record| Some(record.name.as_str()) == named)
            .cloned(),
        (None, _) => still().cloned(),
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
    runs_far_with(&KEPT, look, shell, seen, ask)
}

fn runs_far_with(
    kept: &Mutex<Memory>,
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    ask: impl FnOnce(&Route) -> Option<Vec<Record>>,
) -> Far {
    let Some(shell) = shell else {
        return Far::Nothing;
    };
    let forget = || {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        kept.remove(&shell);
    };
    let before = {
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        // A pane whose shell has ended shows nothing any more.
        kept.retain(|pane, _| look.processes.contains_key(pane));
        kept.get(&shell).cloned()
    };
    let Some((route, by)) = far::connection(look, shell, seen) else {
        // No connection is found in the pane. Where a keeper on the way does not say what it
        // shows, that is not known. Otherwise the pane has left the other machine: it is at a
        // shell of this computer again, or shows something else.
        if look.silent_in(shell, seen).is_some() {
            return Far::Silent(before.map(|kept| (Box::new(kept.record), kept.route)));
        }
        forget();
        return Far::Nothing;
    };
    // What was kept counts for as long as the same process connects the pane.
    let before = before
        .filter(|kept| kept.route == route && kept.by == by)
        .map(|kept| kept.record);
    let Some(records) = ask(&route) else {
        return Far::Silent(before.map(|record| (Box::new(record), route)));
    };
    match shown_now(before.as_ref(), seen.named.as_deref(), &records) {
        Some(record) => {
            let now = Kept {
                route: route.clone(),
                by,
                record: record.clone(),
            };
            let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
            kept.insert(shell, now);
            drop(kept);
            Far::Shows(Box::new(record), route)
        }
        None => {
            forget();
            Far::Nothing
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn record(pid: u32, session: &str, name: &str) -> Record {
        sessions::record(&json!({ "pid": pid, "sessionId": session, "name": name })).unwrap()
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
        assert_eq!(shown_now(None, Some("FERN"), &all), Some(fern.clone()));
        // Another name later: the pane shows another session now.
        assert_eq!(shown_now(Some(&fern), Some("PINE"), &all), Some(pine));
        // Nothing was shown before and nothing says what is shown now.
        assert_eq!(shown_now(None, None, &all), None);
        assert_eq!(shown_now(None, Some("MAPLE"), &all), None);
        assert_eq!(shown_now(None, Some(""), &all), None);
    }

    /// The bug this is for: while Claude Code asks, the border with the name is not drawn.
    #[test]
    fn a_far_session_stays_while_its_name_is_hidden() {
        let (fern, pine) = (record(10, "fern", "FERN"), record(11, "pine", "PINE"));
        let all = [fern.clone(), pine.clone()];
        assert_eq!(shown_now(Some(&fern), None, &all), Some(fern.clone()));
        // A border further up, left by a session that has ended, names none that runs.
        assert_eq!(
            shown_now(Some(&fern), Some("MAPLE"), &all),
            Some(fern.clone())
        );
        // What the session does now comes along.
        let mut busy = fern.clone();
        busy.status = "busy".to_owned();
        let now = [busy.clone(), pine.clone()];
        assert_eq!(shown_now(Some(&fern), None, &now), Some(busy));
        // The conversation went on under a new id in the same process.
        let cleared = record(10, "fern-2", "FERN");
        let now = [cleared.clone(), pine.clone()];
        assert_eq!(shown_now(Some(&fern), None, &now), Some(cleared));
        // It has ended over there: gone, whatever the screen still shows.
        assert_eq!(shown_now(Some(&fern), None, &[pine.clone()]), None);
        assert_eq!(shown_now(Some(&fern), Some("FERN"), &[pine]), None);
    }

    #[test]
    fn two_far_sessions_of_one_name() {
        let (one, two) = (record(10, "one", "FERN"), record(11, "two", "FERN"));
        let all = [one.clone(), two.clone()];
        // The name alone does not say which.
        assert_eq!(shown_now(None, Some("FERN"), &all), None);
        // The one the pane showed before does.
        assert_eq!(shown_now(Some(&two), Some("FERN"), &all), Some(two.clone()));
        assert_eq!(shown_now(Some(&two), None, &all), Some(two));
        // One that was shown under another name is not one of them.
        let pine = record(12, "pine", "PINE");
        let all = [one, pine.clone()];
        assert_eq!(
            shown_now(Some(&pine), Some("FERN"), &all).map(|r| r.pid),
            Some(10)
        );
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
        let shows = |record: &Record| Far::Shows(Box::new(record.clone()), route.clone());
        let far = |look: &Look, seen: &Seen, records: Option<Vec<Record>>| {
            runs_far_with(&kept, look, Some(200), seen, |_| records)
        };
        let hidden = Seen::default();

        // Nothing is known of a pane whose screen names no session.
        assert_eq!(far(&look, &hidden, Some(all.clone())), Far::Nothing);
        assert_eq!(far(&look, &named("FERN"), Some(all.clone())), shows(&fern));
        // It asks: the border is gone, the session is not.
        assert_eq!(far(&look, &hidden, Some(all.clone())), shows(&fern));
        // The machine does not answer: not known, with what was shown last.
        assert_eq!(
            far(&look, &hidden, None),
            Far::Silent(Some((Box::new(fern.clone()), route.clone())))
        );
        assert_eq!(far(&look, &hidden, Some(all.clone())), shows(&fern));
        // Another name: another session, and that one is kept from now on.
        assert_eq!(far(&look, &named("PINE"), Some(all.clone())), shows(&pine));
        assert_eq!(far(&look, &hidden, Some(all.clone())), shows(&pine));
        // It ended over there.
        assert_eq!(far(&look, &hidden, Some(vec![fern.clone()])), Far::Nothing);
        assert_eq!(far(&look, &hidden, Some(all.clone())), Far::Nothing);

        // Another `ssh` in the same pane is another connection: what the one before showed
        // says nothing about it.
        assert_eq!(far(&look, &named("FERN"), Some(all.clone())), shows(&fern));
        let again = connected(220);
        assert_eq!(far(&again, &hidden, Some(all.clone())), Far::Nothing);
        assert_eq!(far(&again, &hidden, None), Far::Silent(None));

        // Back at the shell of this computer: forgotten.
        assert_eq!(far(&look, &named("FERN"), Some(all.clone())), shows(&fern));
        let at_the_shell = Look::written("200 100 Ss ttys001 -zsh", Vec::new());
        assert_eq!(far(&at_the_shell, &hidden, Some(all.clone())), Far::Nothing);
        assert_eq!(far(&look, &hidden, Some(all.clone())), Far::Nothing);

        // The pane is gone: what it showed goes with it.
        assert_eq!(far(&look, &named("FERN"), Some(all.clone())), shows(&fern));
        let closed = Look::written("300 100 Ss ttys002 -zsh", Vec::new());
        let other = runs_far_with(&kept, &closed, Some(300), &hidden, |_| Some(all.clone()));
        assert_eq!(other, Far::Nothing);
        assert!(kept.lock().unwrap().is_empty());
        // And a pane without a shell shows nothing far.
        let none = runs_far_with(&kept, &look, None, &named("FERN"), |_| Some(all.clone()));
        assert_eq!(none, Far::Nothing);
    }
}
