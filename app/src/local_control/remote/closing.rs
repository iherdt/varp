//! Closing a tab, a group or a window for a phone.
//!
//! Where a program still runs or changes to a file are not saved, the Mac asks before it closes,
//! in a dialog on its own screen. Nobody may be there to answer it, so a phone asks its owner
//! itself: `lose` names what they know is lost (`running`, `unsaved`). Is there more, nothing
//! is closed, and the error `asks` comes back with that as its message.

use serde_json::{Value, json};
use warpui::ViewHandle;
use warpui::platform::TerminationMode;

use super::ops::{Ctx, find_group, find_tab, parse_group_id, required_str};
use super::{OpError, OpResult};
use crate::quit_warning::{AtStake, UnsavedStateSummary};
use crate::workspace::Workspace;
use crate::workspace::view::OpenDialogSource;

const RUNNING: &str = "running";
const UNSAVED: &str = "unsaved";

/// Closes the tab `tab`. With the last tab of a window the window closes.
pub(super) fn tab(args: &Value, ctx: &mut Ctx) -> OpResult {
    let (workspace, index) = find_tab(required_str(args, "tab")?, ctx)?;
    close_tabs(&workspace, vec![index], "tab", args, ctx)
}

/// Closes the group `group` with its tabs.
pub(super) fn group(args: &Value, ctx: &mut Ctx) -> OpResult {
    let group_id = parse_group_id(required_str(args, "group")?)?;
    let workspace = find_group(group_id, ctx)?;
    let tabs = workspace.read(ctx, |workspace, _| {
        let tabs = workspace.tabs.iter().enumerate();
        tabs.filter(|(_, tab)| tab.group_id == Some(group_id))
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
    });
    if tabs.is_empty() {
        workspace.update(ctx, |workspace, ctx| {
            workspace.close_tab_group(group_id, ctx)
        });
        return Ok(json!({}));
    }
    close_tabs(&workspace, tabs, "group", args, ctx)
}

/// Closes the window `window` (an id from `state`) with all its tabs.
pub(super) fn window(args: &Value, ctx: &mut Ctx) -> OpResult {
    let wanted = required_str(args, "window")?;
    let window_id = ctx
        .window_ids()
        .find(|id| id.to_string() == wanted)
        .ok_or_else(|| OpError::not_found("no such window"))?;
    let at_stake = UnsavedStateSummary::for_window(window_id, ctx).at_stake(ctx);
    // A phone from before `lose` asked about the programs, and of the files it knew nothing.
    let known = match args.get("lose") {
        Some(_) => known(args),
        None => vec![RUNNING],
    };
    ask(at_stake, &known, "window")?;
    ctx.windows()
        .close_window(window_id, TerminationMode::ForceTerminate);
    Ok(json!({}))
}

fn close_tabs(
    workspace: &ViewHandle<Workspace>,
    tabs: Vec<usize>,
    what: &str,
    args: &Value,
    ctx: &mut Ctx,
) -> OpResult {
    let (views, all) = workspace.read(ctx, |workspace, _| {
        let views = tabs
            .iter()
            .filter_map(|index| workspace.tabs.get(*index))
            .map(|tab| tab.pane_group.downgrade())
            .collect::<Vec<_>>();
        let all = views.len() == workspace.tabs.len();
        (views, all)
    });
    let at_stake = UnsavedStateSummary::for_tabs(views, ctx).at_stake(ctx);
    ask(at_stake, &known(args), what)?;
    if all {
        // The window goes with its last tab, and would ask once more.
        let window_id = workspace.window_id(ctx);
        ctx.windows()
            .close_window(window_id, TerminationMode::ForceTerminate);
        return Ok(json!({}));
    }
    workspace.update(ctx, |workspace, ctx| {
        let source = OpenDialogSource::CloseTab { tab_index: tabs[0] };
        workspace.close_tabs(tabs.into_iter(), source, true, true, ctx);
    });
    Ok(json!({}))
}

fn known(args: &Value) -> Vec<&str> {
    let named = args.get("lose").and_then(Value::as_array);
    named
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The question about what is lost without its being `known`. `what`: a tab, a group, a window.
fn ask(at_stake: AtStake, known: &[&str], what: &str) -> Result<(), OpError> {
    let mut lines = Vec::new();
    if at_stake.running > 0 && !known.contains(&RUNNING) {
        lines.push(match at_stake.running {
            1 => format!("A program is still running in this {what}."),
            many => format!("{many} programs are still running in this {what}."),
        });
    }
    if at_stake.unsaved && !known.contains(&UNSAVED) {
        lines.push(format!("Changes to files in this {what} are not saved."));
    }
    match lines.is_empty() {
        true => Ok(()),
        false => Err(OpError::new("asks", lines.join("\n"))),
    }
}

#[cfg(test)]
#[path = "closing_tests.rs"]
mod tests;
