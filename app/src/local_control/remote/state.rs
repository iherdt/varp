//! The tab list a phone shows: windows, tab groups, tabs and panes.
//!
//! Upstream `tab.list` returns ids and indexes only. A remote client needs the
//! names, colours, groups and whether a pane is busy, in one answer.

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use warpui::{AppContext, ModelContext};

use super::super::LocalControlBridge;
use super::keeper::memory;
use crate::pane_group::PaneGroup;
use crate::tab::TabData;
use crate::terminal::TerminalView;
use crate::terminal::model::TerminalModel;
use crate::workspace::Workspace;

/// Where the ids of this run begin: behind those of every run before it, 65,536 for each second
/// that went by. An id is a number of its own then, and never that of another tab or window after
/// the app was started again.
pub(super) fn first_id(now: SystemTime) -> usize {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    (seconds << 16) as usize
}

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

/// Whether what runs in the pane was typed into the shell of another computer, reached from the
/// pane's own (over `ssh`, or in a container). The name of the computer alone does not say it: a
/// Mac may get another one when it joins a network, and its own shells are its own all the same.
fn is_in_far_shell(terminal_view: &TerminalView, ctx: &AppContext) -> bool {
    terminal_view
        .active_block_session_id()
        .and_then(|id| terminal_view.sessions_model().as_ref(ctx).get(id))
        .is_some_and(|session| {
            !session.is_local()
                && (session.is_ssh_wrapper_session() || session.subshell_info().is_some())
        })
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

/// A title without the mark that an agent puts in front of it and turns while it works
/// ("✳ Fix the build", "⠂ Fix the build"). With the mark the state of all tabs is another one at
/// every turn, and all of it goes out to each phone again, about once a second.
fn still(title: String) -> String {
    let turns = |mark: char| ('\u{2800}'..='\u{28ff}').contains(&mark) || "✳✶✻✽✢·".contains(mark);
    let mut chars = title.chars();
    match (chars.next(), chars.next()) {
        (Some(mark), Some(' ')) if turns(mark) => chars.as_str().to_owned(),
        _ => title,
    }
}

/// A tab's title as a client is told it (`title`): what the favorites go by for a tab without
/// a name of its own that shows no session (`workspace::favorites`).
pub(crate) fn tab_title(pane_group: &PaneGroup, ctx: &AppContext) -> String {
    still(pane_group.display_title(ctx))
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
                let far_shell = is_in_far_shell(terminal_view, ctx);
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
                    // Not one that runs in another computer's shell: a tab that is opened again
                    // with it would run it on this one.
                    if let Some(shown) = command.filter(|_| !far_shell) {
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
        "title": tab_title(pane_group, ctx),
        "custom_title": pane_group.given_name(ctx),
        "color": tab.color().map(|color| color.to_string().to_lowercase()),
        "group": tab.group_id.map(|group_id| group_id.0.to_string()),
        "pinned": tab.pinned,
        "panes": panes,
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use warp_terminal::model::BlockIndex;
    use warpui::{App, WindowId};

    use super::*;
    use crate::terminal::event::BlockMetadataReceivedEvent;
    use crate::terminal::model::block::BlockMetadata;
    use crate::terminal::model::session::{BootstrapSessionType, SessionInfo};
    use crate::terminal::model::terminal_model::SubshellInitializationInfo;
    use crate::terminal::model_events::ModelEvent;
    use crate::workspace::view::tests::{initialize_app, mock_workspace};

    /// The ids of a run begin far behind those of the run before, also when the app is started
    /// again right away, and whatever a phone keeps numbers in holds them whole.
    #[test]
    fn the_ids_of_a_run_begin_behind_those_of_the_run_before() {
        const STARTED: u64 = 1_798_070_400;
        const HUNDRED_YEARS: u64 = 100 * 366 * 86_400;
        let at = |seconds: u64| first_id(UNIX_EPOCH + Duration::from_secs(seconds));
        assert!(at(STARTED + 30) > at(STARTED) + 1_000_000);
        assert!(at(STARTED + HUNDRED_YEARS) < 1 << 53);
        // Counted from 0, the first tab of this run would have the id of an earlier one.
        assert_ne!(at(STARTED), 0);
        assert_ne!(first_id(SystemTime::now()), 0);
    }

    /// Windows are numbered on from where a run begins, as tabs are, and never back.
    #[test]
    fn a_window_has_no_id_of_an_earlier_run() {
        let next = || {
            WindowId::new()
                .to_string()
                .parse::<usize>()
                .expect("a number")
        };
        let first = next() + 1_000;
        WindowId::begin_at(first);
        assert!(next() >= first);
        WindowId::begin_at(0);
        assert!(next() > first);
    }

    #[test]
    fn a_title_stays_the_same_while_the_mark_in_front_of_it_turns() {
        for mark in [
            "\u{2800}", "⠂", "⠐", "\u{28ff}", "✳", "✶", "✻", "✽", "✢", "·",
        ] {
            let title = still(format!("{mark} Fix the build"));
            assert_eq!(title, "Fix the build", "{mark}");
        }
        // Anything else is the title's own.
        for title in [
            "Fix the build",
            "",
            "✳",
            "✳Fix the build",
            ". Fix the build",
            "* Fix the build",
            "~/Code",
        ] {
            assert_eq!(still(title.to_owned()), title);
        }
    }

    /// The tabs are opened again on this computer with the commands that ran in them. One that ran
    /// in the shell of another computer is none of those.
    #[test]
    fn what_runs_in_a_far_shell_is_not_told_as_a_command_of_this_computer() {
        App::test((), |mut app| async move {
            initialize_app(&mut app);
            let workspace = mock_workspace(&mut app);
            let terminal = workspace.update(&mut app, |workspace, ctx| {
                workspace.add_terminal_tab(false, ctx);
                let pane_group = workspace.tabs[1].pane_group.clone();
                let pane_id = pane_group.as_ref(ctx).focused_pane_id(ctx);
                let terminal = pane_group
                    .as_ref(ctx)
                    .terminal_view_from_pane_id(pane_id, ctx)
                    .expect("a terminal");
                terminal
                    .as_ref(ctx)
                    .model
                    .lock()
                    .simulate_long_running_block("sleep 600", "");
                terminal
            });
            // What is told of it when the prompt before it was the one of this shell.
            let told = |shell: SessionInfo, app: &mut App| {
                let id = shell.session_id;
                terminal.update(app, |terminal, ctx| {
                    terminal.sessions_model().update(ctx, |sessions, _| {
                        sessions.register_session_for_test(shell);
                    });
                    terminal.model_event_dispatcher().update(ctx, |_, ctx| {
                        ctx.emit(ModelEvent::BlockMetadataReceived(
                            BlockMetadataReceivedEvent {
                                block_metadata: BlockMetadata::new(Some(id), None),
                                block_index: BlockIndex::zero(),
                                is_after_in_band_command: true,
                                is_done_bootstrapping: true,
                            },
                        ));
                    });
                });
                workspace.read(app, |workspace, ctx| {
                    assert_eq!(terminal.as_ref(ctx).active_block_session_id(), Some(id));
                    let state = workspace_state(workspace, ctx);
                    let pane = &state["tabs"][1]["panes"][0];
                    assert_eq!(pane["busy"], true);
                    pane["running_command"].as_str().map(str::to_owned)
                })
            };
            let shell = |id: u64| SessionInfo::new_for_test().with_id(id);
            let of_another_name =
                |id: u64| shell(id).with_session_type(BootstrapSessionType::WarpifiedRemote);
            let command = Some("sleep 600".to_owned());

            assert_eq!(told(shell(1), &mut app), command);
            // Reached over ssh, by the app's own way of doing that.
            let over_ssh = shell(2).with_ssh_socket_path(PathBuf::from("/tmp/fern"));
            assert_eq!(told(over_ssh, &mut app), None);
            // Reached from the pane's own shell in any other way.
            let mut below = of_another_name(3);
            below.subshell_info = Some(SubshellInitializationInfo {
                spawning_command: "ssh fern".to_owned(),
                was_triggered_by_rc_file_snippet: true,
                env_var_collection_name: None,
                ssh_connection_info: None,
            });
            assert_eq!(told(below, &mut app), None);
            // This computer had got another name just then: the shell is its own all the same.
            assert_eq!(told(of_another_name(4), &mut app), command);
        });
    }
}
