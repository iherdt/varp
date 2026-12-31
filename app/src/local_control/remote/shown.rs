//! Which agent's session each pane shows, and where that session runs.
//!
//! The tab list says in which folder a pane's shell is. For a pane that shows
//! a session that is not always where the work happens: the session may have
//! been started from elsewhere, or it runs on another machine and the pane
//! only shows it over `ssh` or `mosh`. `sessions` answers, for every pane in
//! which a program runs, the session it shows: its name, its id, the folder
//! it runs in, whether it works or waits and since when, as Claude Code's own
//! record of the session says.
//!
//! A session of this Mac is found as `chat.open` finds it. For a pane
//! connected to another machine, that machine's records are asked for once
//! (`far::sessions`), however many panes show sessions there.

use std::collections::HashMap;

use serde_json::{Value, json};
use warpui::AppContext;

use super::agent::which::{self, Runs};
use super::agent::{codex, live};
use super::far::{self, Route};
use super::keeper::{self, Look, Seen, memory};
use super::mirror;
use super::named;
use super::sessions::Record;
use super::state;
use crate::workspace::Workspace;

/// A pane in which a program runs: its shell and the rows it shows.
struct Shown {
    tab: String,
    pane: String,
    shell: Option<u32>,
    rows: Vec<String>,
    title: String,
    /// The id of the terminal, and what started the program, as the pane shows it.
    terminal: String,
    command: String,
    /// A secret in it is hidden.
    hidden: bool,
}

/// The terminals of this computer.
#[derive(Default)]
pub(crate) struct Panes {
    /// In which a program runs.
    busy: Vec<Shown>,
    /// At their prompt.
    free: Vec<memory::Pane>,
}

impl Panes {
    /// Whether no terminal runs a program: then none shows a session, and there is nothing to
    /// look for.
    pub(crate) fn runs_nothing(&self) -> bool {
        self.busy.is_empty()
    }
}

/// Whether tmux, screen or the like was started in some pane by its own name. Asked often: the
/// screens are not read for it.
pub(crate) fn somebody_runs_a_keeper(ctx: &AppContext) -> bool {
    let windows = ctx.window_ids().collect::<Vec<_>>();
    let workspaces = windows
        .into_iter()
        .filter_map(|id| ctx.views_of_type::<Workspace>(id)?.into_iter().next());
    workspaces.into_iter().any(|workspace| {
        workspace.as_ref(ctx).tabs.iter().any(|tab| {
            let pane_group = tab.pane_group.as_ref(ctx);
            pane_group.visible_pane_ids().into_iter().any(|pane_id| {
                pane_group
                    .terminal_view_from_pane_id(pane_id, ctx)
                    .and_then(|view| state::running_command(&view.as_ref(ctx).model.lock()))
                    .is_some_and(|(command, _)| keeper::is_keepers(&command))
            })
        })
    })
}

/// Every terminal there is. Cheap: it reads what the app holds.
pub(crate) fn panes(ctx: &AppContext) -> Panes {
    let mut found = Panes::default();
    for window_id in ctx.window_ids().collect::<Vec<_>>() {
        let Some(workspace) = ctx
            .views_of_type::<Workspace>(window_id)
            .and_then(|workspaces| workspaces.into_iter().next())
        else {
            continue;
        };
        workspace.read(ctx, |workspace, ctx| {
            for tab in &workspace.tabs {
                let pane_group = tab.pane_group.as_ref(ctx);
                for pane_id in pane_group.visible_pane_ids() {
                    let Some(terminal_view) = pane_group.terminal_view_from_pane_id(pane_id, ctx)
                    else {
                        continue;
                    };
                    let terminal = terminal_view.id().to_string();
                    let terminal_view = terminal_view.as_ref(ctx);
                    let busy = state::is_busy(terminal_view);
                    let model = terminal_view.model.lock();
                    if !busy {
                        let does = memory::Does::Waits {
                            name: pane_group.given_name(ctx),
                            last: state::last_command(&model).map(|last| last.about_sessions()),
                        };
                        let tab = tab.pane_group.id().to_string();
                        found.free.push(memory::Pane {
                            terminal,
                            tab,
                            does,
                        });
                        continue;
                    }
                    let command = state::running_command(&model);
                    found.busy.push(Shown {
                        tab: tab.pane_group.id().to_string(),
                        pane: pane_id.to_string(),
                        shell: model.shell_process_info().map(|info| info.pid),
                        rows: mirror::screen_rows(&model),
                        title: model.terminal_title().unwrap_or_default(),
                        terminal,
                        hidden: command.as_ref().is_some_and(|(_, hidden)| *hidden),
                        command: command.map(|(shown, _)| shown).unwrap_or_default(),
                    });
                }
            }
        });
    }
    found
}

/// The tabs that carry a name somebody gave them: the tab's id as text, and
/// the name.
pub(crate) fn named_tabs(ctx: &AppContext) -> Vec<(String, String)> {
    let mut found = Vec::new();
    for window_id in ctx.window_ids().collect::<Vec<_>>() {
        let Some(workspace) = ctx
            .views_of_type::<Workspace>(window_id)
            .and_then(|workspaces| workspaces.into_iter().next())
        else {
            continue;
        };
        found.extend(workspace.read(ctx, |workspace, ctx| {
            workspace
                .tabs
                .iter()
                .filter_map(|tab| {
                    let name = tab.pane_group.as_ref(ctx).given_name(ctx)?;
                    Some((tab.pane_group.id().to_string(), name))
                })
                .collect::<Vec<_>>()
        }));
    }
    found
}

/// The session a pane shows.
pub(crate) struct Place {
    tab: String,
    /// The pane's id, as text.
    pub(crate) pane: String,
    /// The agent's id and its name.
    pub(super) agent: (String, String),
    /// The file of the conversation, for an agent that reports itself.
    pub(super) chat: Option<std::path::PathBuf>,
    pub(crate) name: String,
    pub(super) session: String,
    /// The folder it runs in.
    pub(crate) cwd: String,
    /// What it is doing, in Claude Code's word. Empty when not known.
    pub(crate) status: String,
    /// When that last changed, in milliseconds since 1970. 0 when not known.
    pub(crate) updated: u64,
    pub(super) far: bool,
    /// For a session of another machine: the road the pane took there.
    pub(super) route: Option<Route>,
    /// For a session of another machine that its machine has not confirmed for three minutes
    /// or more: for how many seconds (`which::unseen_said`). It stays listed, as it was known
    /// last, and its status is empty then: not known is not gone, and not at work either.
    pub(super) unseen: Option<u64>,
    /// The agent's version it runs, and the newer one that is installed there by now.
    version: String,
    update: Option<String>,
    /// It can be started again from a client (`agent::claude::restart`).
    restarts: bool,
    /// How many agents of its own it has at work, when that is known and at least one.
    pub(crate) helpers: Option<u32>,
    /// When the plan it wrote for its person to look at last changed, in milliseconds since
    /// 1970, when it has one (`agent::plan`).
    plan: Option<u64>,
    /// Since when it leads, in milliseconds since 1970, when it was told to and that was not
    /// taken back (`agent::leads`).
    lead: Option<u64>,
    /// Whether that is remembered of its conversation at all: one of this computer, with an id
    /// its agent gives it (what `agent.do` with `lead` goes by).
    marked: bool,
}

impl Place {
    /// The id of the tab the pane is in, as text.
    pub(crate) fn tab(&self) -> &str {
        &self.tab
    }

    /// Whether it leads. `None` where that is not remembered of the conversation: the session
    /// of another machine, or one whose agent gives it no id.
    pub(crate) fn leads(&self) -> Option<bool> {
        self.marked.then_some(self.lead.is_some())
    }
}

/// Not for the app's own thread: it looks at the running processes and may
/// ask other machines.
///
/// What the panes show, as the answer to a client: the sessions, and for
/// every tab of `named` (a tab's id and its name) that shows none, when the
/// session of that name last did something.
/// `None` when it cannot be told what runs: then what was known before stands.
pub(super) fn places(panes: Panes, named: Vec<(String, String)>) -> Option<Value> {
    let wanted = Wanted {
        far: true,
        named: true,
    };
    let found = look(panes, wanted)?;
    let resting = resting(&named, &found)
        .into_iter()
        .map(|(tab, updated)| json!({ "tab": tab, "updated": updated }))
        .collect::<Vec<_>>();
    let sessions = found.places.into_iter().map(said).collect::<Vec<_>>();
    Some(json!({ "sessions": sessions, "named": resting }))
}

/// A session as a client is told it. What is not known, or is not so, is left out.
fn said(place: Place) -> Value {
    let mut said = json!({
        "tab": place.tab,
        "pane": place.pane,
        "name": place.name,
        "session": place.session,
        "cwd": place.cwd,
        "status": place.status,
        "updated": place.updated,
        "far": place.far,
        "agent": place.agent.0,
        "restarts": place.restarts,
    });
    if let Some(update) = place.update {
        said["version"] = json!(place.version);
        said["update"] = json!(update);
    }
    if let Some(unseen) = place.unseen {
        said["unseen"] = json!(unseen);
    }
    if let Some(helpers) = place.helpers {
        said["helpers"] = json!(helpers);
    }
    if let Some(plan) = place.plan {
        said["plan"] = json!(plan);
    }
    if let Some(lead) = place.lead {
        said["lead"] = json!(lead);
    }
    said
}

/// For every named tab that shows no session: when the session of its name
/// last did something (milliseconds since 1970), where that is known.
pub(crate) fn resting(named: &[(String, String)], found: &Found) -> Vec<(String, u64)> {
    let showing: std::collections::HashSet<&str> =
        found.places.iter().map(|place| place.tab()).collect();
    named
        .iter()
        .filter(|(tab, _)| !showing.contains(tab.as_str()))
        .filter_map(|(tab, name)| Some((tab.clone(), *found.named.get(name)?)))
        .collect()
}

/// How far a look goes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted {
    /// Also the sessions panes show from other machines: those are asked.
    pub(crate) far: bool,
    /// Also the sessions by their name (see `named`).
    pub(crate) named: bool,
}

/// What a look at the panes finds.
pub(crate) struct Found {
    pub(crate) places: Vec<Place>,
    /// When the session of each name last did something, in milliseconds
    /// since 1970: the sessions that run and the conversations that are
    /// kept, here and on the machines the panes are connected to. Empty when
    /// it was not asked for.
    pub(crate) named: HashMap<String, u64>,
    /// What the look went by, and the agents here that report themselves.
    pub(super) look: Look,
    pub(super) reports: Vec<live::Report>,
}

/// The sessions the panes show, as far as `wanted` says. `None` when it cannot be told what runs.
pub(crate) fn look(panes: Panes, wanted: Wanted) -> Option<Found> {
    let look = Look::here()?;
    let mut in_sessions = Vec::new();
    let mut machines: Vec<(Route, Option<Vec<Record>>)> = Vec::new();
    let mut found = Vec::new();
    let mut codex = Vec::new();
    let reports = dirs::home_dir()
        .map(|home| live::reports(&home, &look.processes))
        .unwrap_or_default();
    for pane in panes.busy {
        let seen = Seen::on(&pane.title, &pane.rows);
        let kept = pane.shell.and_then(|shell| look.kept_in(shell, &seen));
        let silent = match (&kept, pane.shell) {
            (None, Some(shell)) => look.silent_in(shell, &seen),
            _ => None,
        };
        in_sessions.push(memory::Pane {
            terminal: pane.terminal.clone(),
            tab: pane.tab.clone(),
            does: memory::Does::Runs {
                command: pane.command.clone(),
                hidden: pane.hidden,
                kept,
                silent,
            },
        });
        let here = match which::runs_here(&look, pane.shell, &seen, &reports) {
            Some(Runs::Live(report)) => {
                let mut place = place(pane.tab, pane.pane, report.listed());
                place.chat = report.chat();
                place.marked = report.conversation().is_some();
                found.push(place);
                continue;
            }
            Some(Runs::Codex(running)) => {
                codex.push((pane.tab, pane.pane, running));
                continue;
            }
            Some(Runs::Claude(record)) => Some(*record),
            None => None,
        };
        let far = here.is_none();
        let looked = match here {
            Some(record) => Some((record, None, None)),
            None if wanted.far => far_record(&look, &pane, &seen, &mut machines)
                .map(|(record, route, unseen)| (record, Some(route), unseen)),
            None => None,
        };
        let Some((mut record, route, unseen)) = looked else {
            continue;
        };
        // Its machine has not said for a while that it runs: nobody knows what it does now.
        if unseen.is_some() {
            record.status.clear();
        }
        // Of this computer's sessions: another machine is not asked for it.
        let (helpers, plan, lead) = match (far, unseen) {
            (false, None) => (
                super::agent::helpers_here(&record),
                super::agent::plan_here(&record),
                super::agent::lead_since("claude", &record.session),
            ),
            _ => (None, None, None),
        };
        found.push(Place {
            helpers,
            plan,
            lead,
            marked: !far,
            tab: pane.tab,
            pane: pane.pane,
            agent: ("claude".to_owned(), "Claude Code".to_owned()),
            chat: None,
            name: record.name,
            session: record.session,
            cwd: record.cwd,
            status: record.status,
            updated: record.updated,
            far,
            route,
            unseen,
            version: record.version,
            // Claude Code takes its own background sessions to a new version by itself.
            update: record.update.filter(|_| record.job.is_none()),
            restarts: record.job.is_none(),
        });
    }
    in_sessions.extend(panes.free);
    memory::saw(&look, in_sessions);
    found.extend(codex_places(codex));
    let named = match wanted.named {
        false => HashMap::new(),
        true => {
            let running =
                |record: &Record| (!record.helper).then(|| (record.name.clone(), record.updated));
            let mut all: Vec<(String, u64)> = look.records.iter().filter_map(running).collect();
            all.extend(reports.iter().map(|report| {
                let listed = report.listed();
                (listed.name, listed.updated)
            }));
            all.extend(
                found
                    .iter()
                    .map(|place| (place.name.clone(), place.updated)),
            );
            if let Some(home) = dirs::home_dir() {
                all.extend(named::saved(&home));
            }
            for (route, records) in &machines {
                all.extend(records.iter().flatten().filter_map(running));
                all.extend(far::named(route, records.is_some()).unwrap_or_default());
            }
            named::newest(all)
        }
    };
    Some(Found {
        places: found,
        named,
        look,
        reports,
    })
}

/// The conversations of the panes in which Codex runs.
fn codex_places(panes: Vec<(String, String, codex::Running)>) -> Vec<Place> {
    let (Some(runtime), false) = (codex::server::runtime(), panes.is_empty()) else {
        return Vec::new();
    };
    let (places, running): (Vec<_>, Vec<_>) = panes
        .into_iter()
        .map(|(tab, pane, running)| ((tab, pane), running))
        .unzip();
    let listed = runtime.block_on(codex::listed(running));
    places
        .into_iter()
        .zip(listed)
        .filter_map(|((tab, pane), listed)| Some(place(tab, pane, listed?)))
        .collect()
}

fn place(tab: String, pane: String, listed: codex::Listed) -> Place {
    Place {
        lead: super::agent::lead_since(&listed.agent.id, &listed.id),
        marked: true,
        tab,
        pane,
        agent: (listed.agent.id.into_owned(), listed.agent.name.into_owned()),
        chat: None,
        name: listed.name,
        session: listed.id,
        cwd: listed.cwd,
        status: listed.status.to_owned(),
        updated: listed.updated,
        far: false,
        route: None,
        unseen: None,
        version: String::new(),
        update: None,
        restarts: listed.restarts,
        helpers: listed.helpers,
        plan: None,
    }
}

/// The record of the session a pane shows from the machine it is connected
/// to. `machines` holds what the machines asked so far have answered. Which session it is, is
/// asked where it is asked for every pane (`which`). A machine that does not answer just now
/// says nothing: the session the pane showed last stays listed, as it was known then, and with
/// for how long it has not been confirmed once that is a while (`which::unseen_said`).
fn far_record(
    look: &Look,
    pane: &Shown,
    seen: &Seen,
    machines: &mut Vec<(Route, Option<Vec<Record>>)>,
) -> Option<(Record, Route, Option<u64>)> {
    let asked = |route: &Route| match machines.iter().find(|(known, _)| known == route) {
        Some((_, records)) => records.clone(),
        None => {
            let records = far::sessions(route);
            machines.push((route.clone(), records.clone()));
            records
        }
    };
    let session = match which::runs_far(look, pane.shell, seen, asked) {
        which::Far::Shows(session) => session,
        which::Far::Silent(before) => before?,
        which::Far::Nothing => return None,
    };
    let which::FarSession {
        record,
        route,
        unseen,
        ..
    } = *session;
    Some((record, route, which::unseen_said(unseen)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_control::remote::agent::Kind;

    fn listed(id: &str) -> codex::Listed {
        codex::Listed {
            agent: Kind {
                id: "codex".into(),
                name: "Codex".into(),
            },
            id: id.to_owned(),
            name: "FERN".to_owned(),
            cwd: "/garden".to_owned(),
            status: "idle",
            updated: 7,
            restarts: false,
            helpers: None,
        }
    }

    /// What is known of a session beyond the tab it is in stands in the list only when it is
    /// so: agents of its own at work, a plan, that it leads.
    #[test]
    fn a_session_says_that_it_leads_and_since_when() {
        let plain = place("1".to_owned(), "2".to_owned(), listed("thread-fern"));
        assert_eq!(plain.leads(), Some(false));
        // An agent that gives its conversation no id: nothing is remembered of it.
        let nameless = Place {
            marked: false,
            ..place("1".to_owned(), "3".to_owned(), listed("pid-7"))
        };
        assert_eq!(nameless.leads(), None);
        let plain = said(plain);
        assert_eq!(plain["session"], "thread-fern");
        assert_eq!(plain["agent"], "codex");
        for key in ["lead", "helpers", "plan", "unseen"] {
            assert!(plain.get(key).is_none(), "{key}");
        }
        let leads = Place {
            lead: Some(1_800_000_000_000),
            helpers: Some(2),
            plan: Some(1_800_000_000_500),
            ..place("1".to_owned(), "2".to_owned(), listed("thread-pine"))
        };
        assert_eq!(leads.leads(), Some(true));
        let told = said(leads);
        assert_eq!(told["lead"], 1_800_000_000_000u64);
        assert_eq!(told["helpers"], 2);
        assert_eq!(told["plan"], 1_800_000_000_500u64);
    }
}
