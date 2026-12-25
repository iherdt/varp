//! What each pane was in. A keeper's client says which session it shows only while it runs; when
//! it was left, the pane is at its prompt again, and whoever wants to go back needs to know where
//! to. A look (`shown::look`) writes it down, off the app's own thread; that one only reads it.
//!
//! It is known by the pane and the command that ran there: once another command runs, it is over.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::sessions::started as start_of;
use super::{Kept, Look, way_back};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    In,
    /// It was left, and goes on.
    Left,
    /// It has ended.
    Over,
}

#[derive(Debug, Clone)]
struct Was {
    /// What runs in the pane, or ran there last.
    command: String,
    /// What was typed to be in the session first. `command` is another one where Varp typed the
    /// way back into it, which leads nowhere once the session has ended, or on another computer.
    first: String,
    /// Some of it is hidden: it cannot be typed from here.
    hidden: bool,
    kept: Kept,
    /// When its server was started: the number of a process is given again.
    since: Option<u64>,
    now: Now,
}

impl Was {
    fn back(&self) -> String {
        way_back(&self.first, &self.kept)
    }

    fn session(&self) -> Session {
        Session::new(&self.kept, self.back())
    }

    /// Whether `command` is what led into this session: as it was typed, or Varp's way back.
    fn is_by(&self, command: &str) -> bool {
        self.command == command || self.back() == command
    }
}

struct Panes {
    /// By the id of the terminal: what it was in.
    was: BTreeMap<String, Was>,
    /// For a tab with a name that sits at its prompt: the session of exactly that name.
    named: BTreeMap<String, Kept>,
    /// The sessions there are. Empty while nobody waits for one.
    all: Vec<Kept>,
    /// By what Varp typed when it started: what was typed there first.
    typed: BTreeMap<String, String>,
    /// When it was written down.
    at: Option<Instant>,
}
static PANES: Mutex<Panes> = Mutex::new(Panes {
    was: BTreeMap::new(),
    named: BTreeMap::new(),
    all: Vec::new(),
    typed: BTreeMap::new(),
    at: None,
});

fn panes() -> MutexGuard<'static, Panes> {
    PANES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A pane as a look finds it.
pub(crate) struct Pane {
    /// The id of its terminal, and that of its tab.
    pub terminal: String,
    pub tab: String,
    pub does: Does,
}

pub(crate) enum Does {
    /// A program runs in it, started by this command, and shows this session. `silent`: a client
    /// of this keeper runs there, and it could not be told what it shows.
    Runs {
        command: String,
        /// A secret in the command is hidden.
        hidden: bool,
        kept: Option<Kept>,
        silent: Option<&'static str>,
    },
    /// At its prompt. The name is that of its tab.
    Waits {
        name: Option<String>,
        last: Option<Last>,
    },
}

/// What ran last in a pane at its prompt.
#[derive(Debug, Clone)]
pub(crate) struct Last {
    /// As the pane shows it.
    pub command: String,
    pub says: Says,
}

/// What the last line of a command says about a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Says {
    Nothing,
    /// One was left, and its name where the line has it.
    Left(Option<String>),
    /// The way to one ended (ssh), or how to go on is written there ("resume with work api").
    TheWay,
}

/// Writes down what a look at all panes found.
pub(in super::super) fn saw(look: &Look, all: Vec<Pane>) {
    write_down(all, || look.sessions());
}

/// `ask` for all the sessions there are: only when some pane has left one, or waits for one.
fn write_down(all: Vec<Pane>, ask: impl Fn() -> Vec<Kept>) {
    let sessions = OnceCell::new();
    let all_there_are = || sessions.get_or_init(&ask);
    let goes_on = |kept: &Kept| all_there_are().iter().any(|other| other.is(kept));
    let (before, typed) = {
        let panes = panes();
        (panes.was.clone(), panes.typed.clone())
    };
    let shown: Vec<(String, Kept)> = all
        .iter()
        .filter_map(|pane| match &pane.does {
            Does::Runs { kept, .. } => Some((pane.tab.clone(), kept.clone()?)),
            Does::Waits { .. } => None,
        })
        .collect();
    let mut was = BTreeMap::new();
    let mut named = BTreeMap::new();
    for pane in all {
        let known = before.get(&pane.terminal);
        match pane.does {
            Does::Runs {
                command,
                hidden,
                kept,
                silent,
            } => {
                let known = known.filter(|was| was.is_by(&command));
                // A server that was slow this time.
                let remembered = || {
                    let same = |was: &&Was| {
                        was.command == command && was.now == Now::In && silent == Some(was.kept.by)
                    };
                    known.filter(same).map(|was| was.kept.clone())
                };
                let kept = kept.or_else(remembered);
                let first = known
                    .map(|was| was.first.clone())
                    .or_else(|| typed.get(&command).cloned());
                let now = if kept.is_some() { Now::In } else { Now::Over };
                // One that has ended counts for how it was begun.
                let Some(kept) = kept.or_else(|| known.map(|was| was.kept.clone())) else {
                    continue;
                };
                was.insert(
                    pane.terminal,
                    Was {
                        hidden: known.map_or(hidden, |was| was.hidden),
                        first: first.unwrap_or_else(|| command.clone()),
                        since: kept.server.and_then(start_of),
                        command,
                        kept,
                        now,
                    },
                );
            }
            Does::Waits { name, last } => {
                let same =
                    |was: &&Was| last.as_ref().is_none_or(|last| last.command == was.command);
                if let Some(known) = known.filter(same) {
                    let kept = last
                        .as_ref()
                        .and_then(|last| gone_to(last, &known.kept, all_there_are()))
                        .unwrap_or_else(|| known.kept.clone());
                    let now = if goes_on(&kept) { Now::Left } else { Now::Over };
                    let since = kept.server.and_then(start_of);
                    let known = known.clone();
                    was.insert(
                        pane.terminal.clone(),
                        Was {
                            kept,
                            since,
                            now,
                            ..known
                        },
                    );
                }
                let Some(name) = name else { continue };
                let mut same = all_there_are().iter().filter(|kept| kept.name == name);
                if let (Some(kept), None) = (same.next(), same.next()) {
                    // Not next to the pane that shows it.
                    let beside = |(tab, other): &(String, Kept)| *tab == pane.tab && other.is(kept);
                    if !shown.iter().any(|one| beside(one)) {
                        named.insert(pane.terminal, kept.clone());
                    }
                }
            }
        }
    }
    let mut panes = panes();
    *panes = Panes {
        was,
        named,
        all: sessions.into_inner().unwrap_or_default(),
        typed: std::mem::take(&mut panes.typed),
        at: Some(Instant::now()),
    };
}

/// The session that a last line names, where that is another one of the same server than the one
/// that was seen there: inside tmux a client goes from one to another.
fn gone_to(last: &Last, kept: &Kept, all: &[Kept]) -> Option<Kept> {
    let Says::Left(Some(name)) = &last.says else {
        return None;
    };
    let is_it =
        |other: &&Kept| other.by == kept.by && other.server == kept.server && other.name == *name;
    (*name != kept.name).then(|| all.iter().find(is_it).cloned())?
}

/// How long ago a look was written down.
pub(crate) fn age() -> Duration {
    panes().at.map_or(Duration::MAX, |at| at.elapsed())
}

/// A session, for somebody who wants to be in it.
#[derive(Debug)]
pub(crate) struct Session {
    pub by: &'static str,
    pub name: String,
    /// Tells it apart from another one of its name.
    pub id: String,
    /// Whether it can be left from here (`Look::leave`).
    pub leaves: bool,
    /// What is typed to be in it.
    pub back: String,
}

impl Session {
    fn new(kept: &Kept, back: String) -> Self {
        Self {
            by: kept.by,
            name: kept.name.clone(),
            id: kept.id(),
            leaves: super::can_be_left(kept.by),
            back,
        }
    }
}

/// The session that a pane is in while `command` runs there.
pub(crate) fn is_in(pane: &str, command: &str) -> Option<Session> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    (was.now == Now::In && was.command == command).then(|| was.session())
}

/// The session that a pane at its prompt has left, which goes on. Until the next look has seen
/// that, the last line says it.
pub(crate) fn left(pane: &str, last: Option<&Last>) -> Option<Session> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    if last.is_some_and(|last| last.command != was.command) {
        return None;
    }
    if was.now != Now::In {
        return (was.now == Now::Left).then(|| was.session());
    }
    let last = last?;
    if was
        .kept
        .server
        .is_some_and(|server| start_of(server) != was.since)
    {
        return None;
    }
    match &last.says {
        Says::Left(Some(name)) if *name != was.kept.name => {
            let kept = gone_to(last, &was.kept, &panes.all)?;
            let back = way_back(&was.first, &kept);
            Some(Session::new(&kept, back))
        }
        Says::Left(_) => Some(was.session()),
        _ => None,
    }
}

/// The session with the name of the tab that a pane at its prompt is in. Not where the tab says
/// itself how to come back.
pub(crate) fn of_its_name(pane: &str, last: Option<&Last>) -> Option<Session> {
    if last.is_some_and(|last| last.says == Says::TheWay) {
        return None;
    }
    let panes = panes();
    let kept = panes.named.get(pane)?;
    Some(Session::new(kept, kept.back.clone()))
}

/// The command that was typed first, for one of a pane that is Varp's way back into a session, and
/// whether a secret in it is hidden.
pub(crate) fn first(pane: &str, command: &str) -> Option<(String, bool)> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    (was.is_by(command) && was.first != command).then(|| (was.first.clone(), was.hidden))
}

/// Whether some pane was in a session when it was looked at last: it may have left it since.
pub(crate) fn somebody_is_in() -> bool {
    panes().was.values().any(|was| was.now == Now::In)
}

/// For the next start of the app: what a pane is in or has left, if the command that it began with
/// would not lead there again.
pub(crate) fn for_later(pane: &str, first: &str) -> Option<Value> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    // Two panes in one session are both in it again: neither takes it from the other.
    let shares = |(id, other): (&String, &Was)| {
        id != pane && other.now == Now::In && other.kept.id() == was.kept.id()
    };
    let back = match was.back() {
        back if back == was.kept.back && panes.was.iter().any(shares) => was.kept.beside(),
        back => back,
    };
    (was.now != Now::Over && was.first == first && back != first).then(|| {
        json!({
            "back": back,
            "server": was.kept.server,
            "since": was.since,
        })
    })
}

/// What a pane types when the app has started: the way back while the session still runs, else
/// what was typed there. Never both: they are not told apart by how the first one ends.
pub(crate) fn after_a_start(command: &str, later: &Value) -> String {
    let Some(back) = still_there(later) else {
        return command.to_owned();
    };
    let typed = (back.clone(), command.to_owned());
    panes().typed.extend([typed]);
    back
}

/// The way back that `for_later` noted, while the session's server still runs.
pub(crate) fn still_there(later: &Value) -> Option<String> {
    let server = later["server"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    let since = later["since"].as_u64();
    let runs = match server {
        Some(server) => since.is_some() && start_of(server) == since,
        // Claude Code goes on with its own by itself.
        None => true,
    };
    later["back"].as_str().filter(|_| runs).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept(name: &str) -> Kept {
        Kept {
            by: "screen",
            name: name.to_owned(),
            back: format!("screen -d -r 22.{name}"),
            server: Some(22),
        }
    }

    fn runs(command: &str, kept: Option<Kept>, silent: bool) -> Does {
        Does::Runs {
            command: command.to_owned(),
            hidden: false,
            kept,
            silent: silent.then_some("screen"),
        }
    }

    fn last(command: &str, says: Says) -> Last {
        Last {
            command: command.to_owned(),
            says,
        }
    }

    fn waits(name: Option<&str>, last: &Last) -> Does {
        Does::Waits {
            name: name.map(str::to_owned),
            last: Some(last.clone()),
        }
    }

    /// Each in a tab of its own, but for "x/2" beside "x/1".
    fn at(pane: &str, does: Does) -> Pane {
        Pane {
            terminal: format!("test-{pane}"),
            tab: pane.split('/').next().unwrap().to_owned(),
            does,
        }
    }

    const BEGUN: &str = "screen -S api";
    const BACK: &str = "screen -d -r 22.api";

    /// What is written down is one for the app: this is the only test that writes, one thing after
    /// the other.
    #[test]
    fn what_a_pane_was_in() {
        let there_is =
            |names: &'static [&str]| move || names.iter().map(|name| kept(name)).collect();
        let detached = last(BEGUN, Says::Left(Some("api".to_owned())));
        let by_name =
            |pane: &str, last: &Last| of_its_name(pane, Some(last)).map(|session| session.back);

        write_down(
            vec![
                at("a", runs(BEGUN, Some(kept("api")), false)),
                at("b", runs("vim", None, false)),
            ],
            there_is(&["api"]),
        );
        assert_eq!(is_in("test-a", BEGUN).unwrap().id, "22/api");
        assert!(is_in("test-a", "screen").is_none() && is_in("test-b", "vim").is_none());
        assert_eq!(for_later("test-a", BEGUN).unwrap()["back"], BACK);
        assert!(age() < Duration::from_secs(60));

        // Left a moment ago, and not looked since: the line says it. One that ended says nothing.
        assert_eq!(left("test-a", Some(&detached)).unwrap().back, BACK);
        assert!(left("test-a", Some(&last(BEGUN, Says::Nothing))).is_none());
        assert!(left("test-a", Some(&last("ls", Says::Nothing))).is_none());
        assert!(left("test-a", None).is_none(), "it is still in it");

        // A server that is slow changes nothing. Without a client there it is over.
        write_down(vec![at("a", runs(BEGUN, None, true))], there_is(&["api"]));
        assert!(is_in("test-a", BEGUN).is_some());
        write_down(vec![at("a", runs(BEGUN, None, false))], there_is(&["api"]));
        assert!(is_in("test-a", BEGUN).is_none());

        // Seen at its prompt, also when the screen was cleared; and led back by Varp: it counts
        // for how it was begun.
        write_down(
            vec![at("a", runs(BEGUN, Some(kept("api")), false))],
            there_is(&[]),
        );
        write_down(vec![at("a", waits(None, &detached))], there_is(&["api"]));
        assert_eq!(left("test-a", None).unwrap().back, BACK);
        assert_eq!(
            first("test-a", BACK).map(|(first, _)| first).as_deref(),
            Some(BEGUN)
        );
        write_down(
            vec![at("a", runs(BACK, Some(kept("api")), false))],
            there_is(&[]),
        );
        assert_eq!(
            first("test-a", BACK).map(|(first, _)| first).as_deref(),
            Some(BEGUN)
        );
        assert_eq!(for_later("test-a", BEGUN).unwrap()["back"], BACK);
        // The session has ended, also when that way was tried in vain.
        let tried = last(BACK, Says::Nothing);
        write_down(vec![at("a", waits(None, &tried))], there_is(&[]));
        assert!(left("test-a", Some(&tried)).is_none());
        assert_eq!(
            first("test-a", BACK).map(|(first, _)| first).as_deref(),
            Some(BEGUN)
        );

        // Inside, the client went over to another session of that server.
        let other = last("screen", Says::Left(Some("web".to_owned())));
        write_down(
            vec![at("c", runs("screen", Some(kept("api")), false))],
            there_is(&["api"]),
        );
        write_down(
            vec![at("c", waits(None, &other))],
            there_is(&["api", "web"]),
        );
        assert_eq!(
            left("test-c", Some(&other)).unwrap().back,
            "screen -d -r 22.web"
        );

        // A tab with the name of a session, also when it was in it before something else ran.
        let since = last("git status", Says::Nothing);
        write_down(
            vec![at("a", runs(BEGUN, Some(kept("api")), false))],
            there_is(&[]),
        );
        let all = || {
            vec![
                at("a", waits(Some("api"), &since)),
                at("d", waits(Some("web"), &since)),
                at("e/1", runs(BEGUN, Some(kept("api")), false)),
                at("e/2", waits(Some("api"), &since)),
            ]
        };
        write_down(all(), there_is(&["api"]));
        assert!(left("test-a", Some(&since)).is_none());
        assert_eq!(by_name("test-a", &since).as_deref(), Some(BACK));
        assert!(
            by_name("test-d", &since).is_none(),
            "there is none of that name"
        );
        assert!(
            by_name("test-e/2", &since).is_none(),
            "the pane next to it shows it"
        );
        // What the tab says itself comes first, and two of one name are not told apart.
        assert!(by_name("test-a", &last("ssh box", Says::TheWay)).is_none());
        write_down(all(), || {
            vec![
                kept("api"),
                Kept {
                    server: Some(23),
                    ..kept("api")
                },
            ]
        });
        assert!(by_name("test-a", &since).is_none());

        // What Varp typed at its start.
        let me = std::process::id();
        let later = json!({ "back": "screen -x 9.old", "server": me, "since": start_of(me) });
        assert_eq!(after_a_start("screen -S old", &later), "screen -x 9.old");
        write_down(
            vec![at("f", runs("screen -x 9.old", Some(kept("old")), false))],
            there_is(&[]),
        );
        assert_eq!(
            first("test-f", "screen -x 9.old")
                .map(|(first, _)| first)
                .as_deref(),
            Some("screen -S old")
        );

        // Two panes in one session, the second one on purpose: after a start both are in it again.
        let own = "screen -x api";
        write_down(
            vec![
                at("g", runs(BEGUN, Some(kept("api")), false)),
                at("h", runs(own, Some(kept("api")), false)),
            ],
            there_is(&[]),
        );
        assert_eq!(
            for_later("test-g", BEGUN).unwrap()["back"],
            "screen -x 22.api"
        );
        assert!(for_later("test-h", own).is_none(), "as it was typed");
        // Somebody who goes back into it by hand takes it along all the same.
        let gone = last(BEGUN, Says::Left(Some("api".to_owned())));
        assert_eq!(left("test-g", Some(&gone)).unwrap().back, BACK);
    }
}
