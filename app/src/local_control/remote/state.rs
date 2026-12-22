//! The tab list a phone shows: windows, tab groups, tabs and panes.
//!
//! Upstream `tab.list` returns ids and indexes only. A remote client needs the
//! names, colours, groups and whether a pane is busy, in one answer.

use serde_json::{Value, json};
use warpui::{AppContext, ModelContext};

use super::super::LocalControlBridge;
use super::keeper::memory;
use crate::tab::TabData;
use crate::terminal::TerminalView;
use crate::terminal::model::TerminalModel;
use crate::workspace::Workspace;

pub(super) fn app_state(ctx: &mut ModelContext<LocalControlBridge>) -> Value {
    let mut window_ids = ctx.window_ids().collect::<Vec<_>>();
    window_ids.sort_by_key(ToString::to_string);

    let mut windows = Vec::new();
    for (index, window_id) in window_ids.into_iter().enumerate() {
        let Some(workspace) = ctx
            .views_of_type::<Workspace>(window_id)
            .and_then(|workspaces| workspaces.into_iter().next())
        else {
            continue;
        };
        let mut window = workspace.read(ctx, |workspace, ctx| workspace_state(workspace, ctx));
        window["id"] = json!(window_id.to_string());
        window["index"] = json!(index);
        windows.push(window);
    }
    json!({ "windows": windows })
}

pub(crate) fn workspace_state(workspace: &Workspace, ctx: &AppContext) -> Value {
    let active_tab_index = workspace.active_tab_index();
    let tabs = workspace
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| tab_state(tab, index, index == active_tab_index, ctx))
        .collect::<Vec<_>>();

    // Groups in the order their first member appears, which is the order on screen.
    let mut groups = Vec::new();
    let mut seen = Vec::new();
    for tab in &workspace.tabs {
        let Some(group_id) = tab.group_id else {
            continue;
        };
        if seen.contains(&group_id) {
            continue;
        }
        seen.push(group_id);
        if let Some(group) = workspace.tab_groups.get(&group_id) {
            groups.push(json!({
                "id": group_id.0.to_string(),
                "name": group.name,
                "color": group.color.resolve(None).map(|color| color.to_string().to_lowercase()),
                "collapsed": group.collapsed,
                "pinned": group.pinned,
            }));
        }
    }
    json!({ "tabs": tabs, "groups": groups })
}

/// The command a pane ran last.
pub(super) struct LastCommand {
    /// As the pane shows it, with secrets hidden when the app hides them.
    pub(super) shown: String,
    /// As it was typed.
    pub(super) typed: String,
    /// The last line it printed. A tmux client that was detached says so there.
    pub(super) last_line: String,
}

impl LastCommand {
    pub(super) fn about_sessions(&self) -> memory::Last {
        memory::Last {
            command: self.shown.clone(),
            says: super::layouts::says(&self.last_line),
        }
    }

    /// As it is told to others: a way back into a session that Varp typed is the command which
    /// that session was begun with.
    pub(super) fn told(&self, terminal: &str) -> String {
        memory::first(terminal, &self.shown).map_or_else(|| self.shown.clone(), |(first, _)| first)
    }

    /// What is typed to run it again: Varp's own way back leads nowhere once the session has
    /// ended.
    pub(super) fn again(&self, terminal: &str) -> String {
        match memory::first(terminal, &self.shown) {
            Some((first, false)) => first,
            _ => self.typed.clone(),
        }
    }

    /// What is typed to be in that session: a command that is right as it is may hold a secret,
    /// which is not in what is shown.
    pub(super) fn way_into(&self, session: memory::Session) -> String {
        match session.back == self.shown {
            true => self.typed.clone(),
            false => session.back,
        }
    }
}

/// Whether a program has the pane. A shell may start tmux by itself and never come to its prompt.
pub(super) fn is_busy(terminal_view: &TerminalView) -> bool {
    terminal_view.is_long_running() || terminal_view.model.lock().is_alt_screen_active()
}

/// Longest command that is offered again.
const MAX_LAST_COMMAND: usize = 4096;
/// How many rows from the end of the output are searched for its last line.
const LAST_LINE_ROWS: usize = 6;
const MAX_LAST_LINE: usize = 200;

/// The command a pane runs right now, as the pane shows it, and whether the app hides a secret
/// in it (then it cannot be run again elsewhere from what is shown).
pub(super) fn running_command(model: &TerminalModel) -> Option<(String, bool)> {
    let block_list = model.block_list();
    let block = block_list
        .blocks()
        .iter()
        .rev()
        .find(|block| !block.is_command_empty())?;
    if block.finished() {
        return None;
    }
    let shown = block.command_to_string().trim().to_owned();
    if shown.is_empty() || shown.len() > MAX_LAST_COMMAND {
        return None;
    }
    let typed = block.command_with_secrets_unobfuscated(false);
    Some((shown.clone(), typed.trim() != shown))
}

/// The last command that ran to its end in the pane, if the pane still shows it.
pub(super) fn last_command(model: &TerminalModel) -> Option<LastCommand> {
    let block_list = model.block_list();
    let transcript_scope = block_list.transcript_scope();
    let block = block_list.blocks().iter().rev().find(|block| {
        block.finished() && !block.is_command_empty() && block.is_visible(transcript_scope)
    })?;
    let typed = block.command_with_secrets_unobfuscated(false);
    let typed = typed.trim();
    if typed.is_empty() || typed.len() > MAX_LAST_COMMAND {
        return None;
    }
    let output = block
        .output_grid()
        .contents_to_string(false, Some(LAST_LINE_ROWS));
    Some(LastCommand {
        shown: block.command_to_string().trim().to_owned(),
        typed: typed.to_owned(),
        last_line: last_line(&output),
    })
}

/// The name a terminal at its prompt keeps from the session it left (`layouts::left_name`).
/// `title` is the one it had while the last command ran.
pub(crate) fn name_left_behind(model: &TerminalModel, title: &str) -> Option<String> {
    let last = last_command(model)?;
    super::layouts::left_name(&last.last_line, title)
}

/// The last line of `output` that has text, cut to a length that fits a state answer.
/// zsh marks output that ended without a newline with a `%` (`#` for root) on a line of
/// its own; tmux's last words end that way, so the mark is not what is asked for.
fn last_line(output: &str) -> String {
    output
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty() && !matches!(*line, "%" | "#"))
        .unwrap_or_default()
        .chars()
        .take(MAX_LAST_LINE)
        .collect()
}

fn tab_state(tab: &TabData, index: usize, is_active: bool, ctx: &AppContext) -> Value {
    let pane_group = tab.pane_group.as_ref(ctx);
    let focused_pane_id = pane_group.focused_pane_id(ctx);
    let panes = pane_group
        .visible_pane_ids()
        .into_iter()
        .map(|pane_id| {
            let mut pane = json!({
                "id": pane_id.to_string(),
                "focused": pane_id == focused_pane_id,
                "terminal": false,
            });
            if let Some(terminal_view) = pane_group.terminal_view_from_pane_id(pane_id, ctx) {
                let terminal = terminal_view.id().to_string();
                let session = |session: memory::Session| {
                    let mut said =
                        json!({ "by": session.by, "name": session.name, "id": session.id });
                    if session.leaves {
                        said["leaves"] = json!(true);
                    }
                    said
                };
                let terminal_view = terminal_view.as_ref(ctx);
                let size = terminal_view.size_info();
                let busy = is_busy(terminal_view);
                pane["terminal"] = json!(true);
                pane["busy"] = json!(busy);
                let tab = tab.pane_group.id().to_string();
                if super::agent::starts_again(&tab, &pane_id.to_string()) {
                    pane["restarting"] = json!(true);
                }
                pane["rows"] = json!(size.rows());
                pane["cols"] = json!(size.columns());
                pane["cwd"] = json!(terminal_view.pwd());
                // True while a viewer's `pane.resize` is in force.
                pane["resized"] = json!(terminal_view.has_remote_size_override());
                // At the prompt: what ran last, so a viewer can offer to run it again
                // (`pane.rerun`), and how it ended.
                if !busy {
                    let model = terminal_view.model.lock();
                    let last = last_command(&model);
                    // The session that it has left, or the one with the name of its tab: a viewer
                    // can offer to go (back) into it (`pane.rerun` with `left`).
                    let about = last.as_ref().map(LastCommand::about_sessions);
                    let left = memory::left(&terminal, about.as_ref())
                        .or_else(|| memory::of_its_name(&terminal, about.as_ref()));
                    if let Some(left) = left {
                        pane["left"] = session(left);
                    }
                    if let Some(last) = last {
                        pane["last_command"] = json!(last.told(&terminal));
                        pane["last_line"] = json!(last.last_line);
                    }
                } else {
                    // While a program runs: what started it, so a viewer can open the same
                    // tab on another Mac (`layout.open`).
                    let model = terminal_view.model.lock();
                    let command = running_command(&model);
                    let shown = command.as_ref().map(|(shown, _)| shown.as_str());
                    // tmux, screen or another keeper of sessions: which one, and the session.
                    if let Some(kept) = memory::is_in(&terminal, shown.unwrap_or_default()) {
                        pane["kept"] = session(kept);
                    }
                    if let Some(shown) = command {
                        let (shown, secret) = memory::first(&terminal, &shown.0).unwrap_or(shown);
                        pane["running_command"] = json!(shown);
                        if secret {
                            pane["running_command_secret"] = json!(true);
                        }
                    }
                }
            }
            pane
        })
        .collect::<Vec<_>>();

    json!({
        "id": tab.pane_group.id().to_string(),
        "index": index,
        "active": is_active,
        "title": pane_group.display_title(ctx),
        "custom_title": pane_group.given_name(ctx),
        "color": tab.color().map(|color| color.to_string().to_lowercase()),
        "group": tab.group_id.map(|group_id| group_id.0.to_string()),
        "pinned": tab.pinned,
        "panes": panes,
    })
}
