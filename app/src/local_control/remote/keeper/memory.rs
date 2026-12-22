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

use super::super::sessions::started;
use super::{Kept, Look, way_back};

struct Was {
    command: String,
    kept: Kept,
    /// When its server was started: the number of a process is given again.
    since: Option<u64>,
    /// It was left, and goes on.
    left: bool,
}

impl Was {
    fn session(&self) -> Session {
        Session {
            by: self.kept.by,
            name: self.kept.name.clone(),
            back: way_back(&self.command, &self.kept),
        }
    }
}

/// By the id of the terminal: what it was in, and for a tab with a name that sits at its prompt
/// the session of exactly that name. And when that was written down.
struct Panes {
    was: BTreeMap<String, Was>,
    named: BTreeMap<String, Kept>,
    at: Option<Instant>,
}
static PANES: Mutex<Panes> = Mutex::new(Panes {
    was: BTreeMap::new(),
    named: BTreeMap::new(),
    at: None,
});

fn panes() -> MutexGuard<'static, Panes> {
    PANES.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A pane as a look finds it.
pub(crate) enum Pane {
    /// A program runs in it, started by this command, and shows this session.
    Busy { command: String, kept: Option<Kept> },
    /// At its prompt. The name is that of its tab.
    Free { name: Option<String> },
}

/// Writes down what a look at all panes found.
pub(in super::super) fn saw(look: &Look, all: Vec<(String, Pane)>) {
    // Asked only when some pane has left a session, or waits for one.
    let sessions = OnceCell::new();
    let all_there_are = || sessions.get_or_init(|| look.sessions()).iter();
    let goes_on = |kept: &Kept| {
        let whole = |kept: &Kept| (kept.by, kept.name.clone(), kept.server);
        all_there_are().any(|other| whole(other) == whole(kept))
    };
    let before: BTreeMap<String, (String, Kept)> = {
        let panes = panes();
        let one =
            |(pane, was): (&String, &Was)| (pane.clone(), (was.command.clone(), was.kept.clone()));
        panes.was.iter().map(one).collect()
    };
    let mut was = BTreeMap::new();
    let mut named = BTreeMap::new();
    for (pane, now) in all {
        let known = before.get(&pane);
        match now {
            Pane::Busy { command, kept } => {
                // A look may not have found it this time: a server was slow.
                let kept = kept.or_else(|| {
                    let (_, kept) = known.filter(|(before, _)| *before == command)?;
                    Some(kept.clone())
                });
                let Some(kept) = kept else { continue };
                let since = kept.server.and_then(started);
                let left = false;
                was.insert(
                    pane,
                    Was {
                        command,
                        kept,
                        since,
                        left,
                    },
                );
            }
            Pane::Free { name } => {
                if let Some((command, kept)) = known.filter(|(_, kept)| goes_on(kept)) {
                    let since = kept.server.and_then(started);
                    let (command, kept, left) = (command.clone(), kept.clone(), true);
                    was.insert(
                        pane,
                        Was {
                            command,
                            kept,
                            since,
                            left,
                        },
                    );
                    continue;
                }
                let Some(name) = name else { continue };
                let mut same = all_there_are().filter(|kept| kept.name == name);
                if let (Some(kept), None) = (same.next(), same.next()) {
                    named.insert(pane, kept.clone());
                }
            }
        }
    }
    let at = Some(Instant::now());
    *panes() = Panes { was, named, at };
}

/// How long ago a look was written down.
pub(crate) fn age() -> Duration {
    panes().at.map_or(Duration::MAX, |at| at.elapsed())
}

/// A session, for somebody who wants to be in it.
pub(crate) struct Session {
    pub by: &'static str,
    pub name: String,
    /// What is typed for that.
    pub back: String,
}

/// The session that a pane is in while `command` runs there.
pub(crate) fn is_in(pane: &str, command: &str) -> Option<Session> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    (!was.left && was.command == command).then(|| was.session())
}

/// The session that a pane at its prompt has left, which goes on. `command` is the last one there.
pub(crate) fn left(pane: &str, command: &str) -> Option<Session> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    (was.left && was.command == command).then(|| was.session())
}

/// The session with the name of the tab that a pane at its prompt is in.
pub(crate) fn of_its_name(pane: &str) -> Option<Session> {
    let panes = panes();
    let kept = panes.named.get(pane)?;
    Some(Session {
        by: kept.by,
        name: kept.name.clone(),
        back: kept.back.clone(),
    })
}

/// For the next start of the app: what a pane is in, if its command would not lead there again.
pub(crate) fn for_later(pane: &str, command: &str) -> Option<Value> {
    let panes = panes();
    let was = panes.was.get(pane)?;
    let back = way_back(command, &was.kept);
    (was.command == command && back != command).then(|| {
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
    let server = later["server"]
        .as_u64()
        .and_then(|pid| u32::try_from(pid).ok());
    let since = later["since"].as_u64();
    let runs = match server {
        Some(server) => since.is_some() && started(server) == since,
        // Claude Code goes on with its own by itself.
        None => true,
    };
    match later["back"].as_str().filter(|_| runs) {
        Some(back) => back.to_owned(),
        None => command.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is written down is one for the app: this is the only test that writes.
    #[test]
    fn a_pane_that_left_its_session() {
        let look = |listing: &str| Look::written(listing, Vec::new());
        let nothing = look("1 0 Ss ?? launchd");
        let kept = |name: &str| Kept {
            by: "screen",
            name: name.to_owned(),
            back: format!("screen -x 22.{name}"),
            server: Some(22),
        };
        let busy = |command: &str, kept: Option<Kept>| Pane::Busy {
            command: command.to_owned(),
            kept,
        };
        let at = |pane: &str, now: Pane| (format!("test-{pane}"), now);
        let command = "screen -S api";

        saw(
            &nothing,
            vec![
                at("a", busy(command, Some(kept("api")))),
                at("b", busy("vim", None)),
            ],
        );
        assert_eq!(is_in("test-a", command).unwrap().name, "api");
        assert!(is_in("test-a", "screen").is_none() && is_in("test-b", "vim").is_none());
        assert!(left("test-a", command).is_none(), "it is still in it");
        assert_eq!(
            for_later("test-a", command).unwrap()["back"],
            "screen -x 22.api"
        );
        assert!(age() < Duration::from_secs(60));
        // One look that does not find it changes nothing.
        saw(&nothing, vec![at("a", busy(command, None))]);
        assert!(is_in("test-a", command).is_some());

        // At its prompt, and the session is gone: nothing leads back.
        saw(&nothing, vec![at("a", Pane::Free { name: None })]);
        assert!(left("test-a", command).is_none() && of_its_name("test-a").is_none());
    }
}
