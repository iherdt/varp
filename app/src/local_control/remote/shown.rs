//! Which Claude Code session each pane shows, and where that session runs.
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

use serde_json::{Value, json};
use warpui::ModelContext;

use super::super::LocalControlBridge;
use super::far::{self, Route};
use super::mirror;
use super::sessions::{self, Processes, Record};
use crate::workspace::Workspace;

/// A pane in which a program runs: its shell and the rows it shows.
pub(super) struct Shown {
    tab: String,
    pane: String,
    shell: Option<u32>,
    rows: Vec<String>,
}

/// Every pane in which a program runs. Cheap: it reads what the app holds.
pub(super) fn panes(ctx: &mut ModelContext<LocalControlBridge>) -> Vec<Shown> {
    let mut found = Vec::new();
    for window_id in ctx.window_ids().collect::<Vec<_>>() {
        let Some(workspace) = ctx
            .views_of_type::<Workspace>(window_id)
            .and_then(|workspaces| workspaces.into_iter().next())
        else {
            continue;
        };
        found.extend(workspace.read(ctx, |workspace, ctx| {
            let mut found = Vec::new();
            for tab in &workspace.tabs {
                let pane_group = tab.pane_group.as_ref(ctx);
                for pane_id in pane_group.visible_pane_ids() {
                    let Some(terminal_view) = pane_group.terminal_view_from_pane_id(pane_id, ctx)
                    else {
                        continue;
                    };
                    let terminal_view = terminal_view.as_ref(ctx);
                    if !terminal_view.is_long_running() {
                        continue;
                    }
                    let model = terminal_view.model.lock();
                    found.push(Shown {
                        tab: tab.pane_group.id().to_string(),
                        pane: pane_id.to_string(),
                        shell: model.shell_process_info().map(|info| info.pid),
                        rows: mirror::screen_rows(&model),
                    });
                }
            }
            found
        }));
    }
    found
}

/// The sessions those panes show. Not for the app's own thread: it looks at
/// the running processes and may ask other machines.
pub(super) fn places(shown: Vec<Shown>) -> Value {
    let processes = sessions::processes();
    let records = dirs::home_dir()
        .map(|home| sessions::records(&home))
        .unwrap_or_default();
    let mut machines: Vec<(Route, Option<Vec<Record>>)> = Vec::new();
    let mut found = Vec::new();
    for pane in shown {
        let here = sessions::resolve_record(
            pane.shell,
            &pane.rows,
            &records,
            &processes,
            sessions::tmux_location,
        );
        let far = here.is_none();
        let Some(record) = here.or_else(|| far_record(&pane, &processes, &mut machines)) else {
            continue;
        };
        found.push(json!({
            "tab": pane.tab,
            "pane": pane.pane,
            "name": record.name,
            "session": record.session,
            "cwd": record.cwd,
            "status": record.status,
            "updated": record.updated,
            "far": far,
        }));
    }
    json!({ "sessions": found })
}

/// The record of the session a pane shows from the machine it is connected
/// to. `machines` holds what the machines asked so far have answered.
fn far_record(
    pane: &Shown,
    processes: &Processes,
    machines: &mut Vec<(Route, Option<Vec<Record>>)>,
) -> Option<Record> {
    let name = sessions::name_on_screen(&pane.rows)?;
    let route = far::route(pane.shell?, processes, far::args_of)?;
    let at = match machines.iter().position(|(known, _)| *known == route) {
        Some(at) => at,
        None => {
            let records = far::sessions(&route);
            machines.push((route, records));
            machines.len() - 1
        }
    };
    let mut named = machines[at]
        .1
        .as_ref()?
        .iter()
        .filter(|record| record.name == name);
    match (named.next(), named.next()) {
        (Some(record), None) => Some(record.clone()),
        _ => None,
    }
}
