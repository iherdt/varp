//! The tab list a phone shows: windows, tab groups, tabs and panes.
//!
//! Upstream `tab.list` returns ids and indexes only. A remote client needs the
//! names, colours, groups and whether a pane is busy, in one answer.

use serde_json::{Value, json};
use warpui::{AppContext, ModelContext};

use super::super::LocalControlBridge;
use crate::tab::TabData;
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

fn workspace_state(workspace: &Workspace, ctx: &AppContext) -> Value {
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
                let terminal_view = terminal_view.as_ref(ctx);
                let size = terminal_view.size_info();
                pane["terminal"] = json!(true);
                pane["busy"] = json!(terminal_view.is_long_running());
                pane["rows"] = json!(size.rows());
                pane["cols"] = json!(size.columns());
                pane["cwd"] = json!(terminal_view.pwd());
                // True while a viewer's `pane.resize` is in force.
                pane["resized"] = json!(terminal_view.has_remote_size_override());
            }
            pane
        })
        .collect::<Vec<_>>();

    json!({
        "id": tab.pane_group.id().to_string(),
        "index": index,
        "active": is_active,
        "title": pane_group.display_title(ctx),
        "custom_title": pane_group.custom_title(ctx),
        "color": tab.color().map(|color| color.to_string().to_lowercase()),
        "group": tab.group_id.map(|group_id| group_id.0.to_string()),
        "pinned": tab.pinned,
        "panes": panes,
    })
}
