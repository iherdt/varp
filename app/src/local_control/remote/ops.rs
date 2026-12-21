//! Requests that run on the main thread and answer at once.

use std::str::FromStr as _;

use ::local_control::auth::CredentialGrant;
use ::local_control::{ActionKind, PROTOCOL_VERSION, RequestEnvelope};
use base64::Engine as _;
use serde_json::{Value, json};
use warpui::{ModelContext, ViewHandle};

use super::super::LocalControlBridge;
use super::{OpError, OpResult, REMOTE_PROTOCOL_VERSION, Request, state};
use crate::pane_group::{PaneGroup, PaneId};
use crate::terminal::TerminalView;
use crate::workspace::Workspace;
use crate::workspace::tab_group::TabGroupId;
use crate::workspace::view::remote_ops::RemoteGroupOp;

type Ctx<'a> = ModelContext<'a, LocalControlBridge>;

/// The operations `handle` answers. `pane.subscribe`, `pane.unsubscribe`,
/// `agent.*`, `chat.open`, `chat.close`, `chat.earlier`, `push.*`, `sessions`, `watch` and `unwatch` are handled by the
/// connection, which owns their tasks, and so are `pane.resize` and
/// `pane.restore`, which it undoes when it ends, and `file.put`, whose
/// unfinished files it removes.
const OPERATIONS: &[&str] = &[
    "hello",
    "state",
    "control",
    "pane.write",
    "pane.run",
    "pane.rerun",
    "pane.subscribe",
    "pane.unsubscribe",
    "pane.resize",
    "pane.restore",
    "agent.open",
    "agent.close",
    "agent.do",
    "agent.addon",
    "chat.open",
    "chat.close",
    "chat.earlier",
    "file.put",
    "push.register",
    "push.unregister",
    "push.get",
    "push.test",
    "push.seen",
    "push.activity",
    "sessions",
    "group.collapse",
    "group.expand",
    "group.rename",
    "group.create",
    "group.add_tab",
    "group.remove_tab",
    "group.ungroup",
    "group.close",
    "tab.pin",
    "tab.unpin",
    "tab.rename",
    "tab.move",
    "layout.open",
    "watch",
    "unwatch",
];

pub(super) fn handle(
    bridge: &mut LocalControlBridge,
    request: &Request,
    ctx: &mut Ctx,
) -> OpResult {
    let args = &request.args;
    match request.op.as_str() {
        "hello" => Ok(hello()),
        "state" => Ok(state::app_state(ctx)),
        "control" => control(bridge, args, ctx),
        "pane.write" => pane_write(args, ctx),
        "pane.run" => pane_run(args, ctx),
        "pane.rerun" => pane_rerun(args, ctx),
        "group.collapse" => group_op(args, ctx, |group_id, _| {
            Ok(RemoteGroupOp::SetCollapsed {
                group_id,
                collapsed: true,
            })
        }),
        "group.expand" => group_op(args, ctx, |group_id, _| {
            Ok(RemoteGroupOp::SetCollapsed {
                group_id,
                collapsed: false,
            })
        }),
        "group.rename" => group_op(args, ctx, |group_id, args| {
            Ok(RemoteGroupOp::Rename {
                group_id,
                name: optional_str(args, "name")?,
            })
        }),
        "group.ungroup" => group_op(args, ctx, |group_id, _| {
            Ok(RemoteGroupOp::Ungroup { group_id })
        }),
        "group.close" => group_op(args, ctx, |group_id, _| {
            Ok(RemoteGroupOp::Close { group_id })
        }),
        "group.create" => {
            let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
            let name = optional_str(args, "name")?;
            apply_group_op(
                &workspace,
                RemoteGroupOp::NewFromTab { tab_index, name },
                ctx,
            )
        }
        "group.add_tab" => {
            let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
            let group_id = parse_group_id(required_str(args, "group")?)?;
            apply_group_op(
                &workspace,
                RemoteGroupOp::MoveTab {
                    tab_index,
                    group_id,
                },
                ctx,
            )
        }
        "group.remove_tab" => {
            let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
            apply_group_op(&workspace, RemoteGroupOp::RemoveTab { tab_index }, ctx)
        }
        "tab.pin" => tab_pin(args, true, ctx),
        "tab.unpin" => tab_pin(args, false, ctx),
        "tab.rename" => tab_rename(args, ctx),
        "tab.move" => tab_move(args, ctx),
        "layout.open" => layout_open(args, ctx),
        other => Err(OpError::new(
            "unknown_op",
            format!("unknown operation {other:?}"),
        )),
    }
}

fn hello() -> Value {
    json!({
        "protocol": REMOTE_PROTOCOL_VERSION,
        "operations": OPERATIONS,
        "control_protocol": PROTOCOL_VERSION,
        "control_actions": ActionKind::implemented_metadata()
            .into_iter()
            .map(|metadata| metadata.name)
            .collect::<Vec<_>>(),
        "app_version": warp_core::channel::ChannelState::app_version(),
        "channel": warp_core::channel::ChannelState::channel().to_string(),
        "host": gethostname(),
    })
}

pub(super) fn gethostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length and the call writes at most that much.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
    if status != 0 {
        return None;
    }
    let end = buffer
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(buffer.len());
    String::from_utf8(buffer[..end].to_vec()).ok()
}

/// Runs one action of Warp's own control catalog, for example `tab.rename`,
/// `tab.create`, `pane.split`, `theme.set` or `setting.set`.
///
/// The request is built in process and bound to a fresh single-action grant,
/// so it passes the same checks as a request from `warpctrl`.
fn control(bridge: &mut LocalControlBridge, args: &Value, ctx: &mut Ctx) -> OpResult {
    let action = required_str(args, "action")?;
    let envelope = json!({
        "protocol_version": PROTOCOL_VERSION,
        "request_id": uuid::Uuid::new_v4().to_string(),
        "target": args.get("target").cloned().unwrap_or_else(|| json!({})),
        "action": {
            "kind": action,
            "params": args.get("params").cloned().unwrap_or_else(|| json!({})),
        },
    });
    let request: RequestEnvelope = serde_json::from_value(envelope)
        .map_err(|err| OpError::bad_request(format!("not a control request: {err}")))?;
    let Some(instance_id) = bridge.instance_id().cloned() else {
        return Err(OpError::new(
            "control_unavailable",
            "Warp Control is not running in this app",
        ));
    };
    let grant = CredentialGrant::new(
        instance_id,
        request.action.kind,
        chrono::Duration::seconds(30),
    );
    let response = bridge.handle_request(request, grant, ctx);
    let value =
        serde_json::to_value(&response).map_err(|err| OpError::new("internal", err.to_string()))?;
    let outcome = value.get("response").cloned().unwrap_or(value);
    if outcome.get("status").and_then(Value::as_str) == Some("error") {
        let error = outcome.get("error").cloned().unwrap_or(Value::Null);
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("the control action failed")
            .to_owned();
        return Err(OpError::new("control_error", message));
    }
    Ok(outcome.get("data").cloned().unwrap_or(outcome))
}

/// Address of one pane: the tab id and pane id that `state` reports.
#[derive(Debug, Clone)]
pub(super) struct PaneRef {
    pub tab: String,
    pub pane: Option<String>,
}

impl PaneRef {
    pub fn from_args(args: &Value) -> Result<Self, OpError> {
        Ok(Self {
            tab: required_str(args, "tab")?.to_owned(),
            pane: optional_str(args, "pane")?,
        })
    }

    pub fn key(&self) -> String {
        match &self.pane {
            Some(pane) => format!("{}/{}", self.tab, pane),
            None => self.tab.clone(),
        }
    }

    /// The terminal in this pane. Without a pane id it is the tab's active terminal.
    pub fn terminal_view(&self, ctx: &mut Ctx) -> Result<ViewHandle<TerminalView>, OpError> {
        let (workspace, tab_index) = find_tab(&self.tab, ctx)?;
        let pane_group = workspace
            .read(ctx, |workspace, _| {
                workspace.tab_views().nth(tab_index).cloned()
            })
            .ok_or_else(|| OpError::not_found("the tab is gone"))?;
        pane_group
            .read(ctx, |pane_group, ctx| {
                let pane_id = match &self.pane {
                    Some(wanted) => pane_group
                        .visible_pane_ids()
                        .into_iter()
                        .find(|pane_id| &pane_id.to_string() == wanted),
                    None => pane_group
                        .active_session_id(ctx)
                        .map(PaneId::from)
                        .or_else(|| Some(pane_group.focused_pane_id(ctx))),
                }?;
                pane_group.terminal_view_from_pane_id(pane_id, ctx)
            })
            .ok_or_else(|| OpError::not_found("no terminal in that pane"))
    }
}

fn pane_write(args: &Value, ctx: &mut Ctx) -> OpResult {
    let bytes = match (args.get("data"), args.get("text")) {
        (Some(Value::String(data)), _) => base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|err| OpError::bad_request(format!("data is not base64: {err}")))?,
        (_, Some(Value::String(text))) => text.clone().into_bytes(),
        _ => return Err(OpError::bad_request("give data (base64) or text")),
    };
    if bytes.is_empty() {
        return Ok(json!({ "written": 0 }));
    }
    let count = bytes.len();
    write(&PaneRef::from_args(args)?, bytes, ctx)?;
    Ok(json!({ "written": count }))
}

/// Types into the program that runs in a pane.
pub(super) fn write(pane: &PaneRef, bytes: Vec<u8>, ctx: &mut Ctx) -> Result<(), OpError> {
    let terminal_view = pane.terminal_view(ctx)?;
    terminal_view.update(ctx, |terminal_view, ctx| {
        if !terminal_view.is_long_running() {
            return Err(OpError::new(
                "pane_idle",
                "the pane is at the prompt; use pane.run to run a command",
            ));
        }
        if terminal_view.write_user_bytes_to_pty(bytes, ctx) {
            Ok(())
        } else {
            Err(OpError::new(
                "pane_agent_controlled",
                "an agent controls this pane right now",
            ))
        }
    })
}

/// Largest size a viewer may ask for; the pane's own size is the real limit.
const MAX_REMOTE_COLS: u64 = 500;
const MAX_REMOTE_ROWS: u64 = 300;

/// The (rows, cols) a `pane.resize` request asks for.
pub(super) fn requested_size(args: &Value) -> Result<(usize, usize), OpError> {
    let number = |key: &str, max: u64| match args.get(key).and_then(Value::as_u64) {
        Some(value) if (2..=max).contains(&value) => Ok(value as usize),
        _ => Err(OpError::bad_request(format!(
            "{key} must be a number from 2 to {max}"
        ))),
    };
    Ok((
        number("rows", MAX_REMOTE_ROWS)?,
        number("cols", MAX_REMOTE_COLS)?,
    ))
}

/// Asks a pane to use a viewer's size, or with `None` to go back to its own.
pub(super) fn pane_resize(pane: &PaneRef, size: Option<(usize, usize)>, ctx: &mut Ctx) -> OpResult {
    let terminal_view = pane.terminal_view(ctx)?;
    let (rows, cols) = terminal_view.update(ctx, |terminal_view, ctx| {
        terminal_view.set_remote_size_override(size, ctx)
    });
    Ok(json!({ "rows": rows, "cols": cols, "resized": size.is_some() }))
}

fn pane_run(args: &Value, ctx: &mut Ctx) -> OpResult {
    let command = required_str(args, "command")?.to_owned();
    if command.trim().is_empty() {
        return Err(OpError::bad_request("command is empty"));
    }
    let terminal_view = PaneRef::from_args(args)?.terminal_view(ctx)?;
    terminal_view.update(ctx, |terminal_view, ctx| {
        if terminal_view.is_long_running() {
            return Err(OpError::new(
                "pane_busy",
                "a program is running in the pane; use pane.write to type into it",
            ));
        }
        terminal_view.execute_command_or_set_pending(&command, ctx);
        Ok(json!({}))
    })
}

/// Runs the pane's last command again: the one `state` reports as `last_command`.
/// The command itself stays on this side, so one that holds a secret is run as it
/// was typed while a viewer only ever sees it the way the pane shows it. With
/// `expect`, nothing runs when the last command is no longer the one the viewer saw.
fn pane_rerun(args: &Value, ctx: &mut Ctx) -> OpResult {
    let expect = args
        .get("expect")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let terminal_view = PaneRef::from_args(args)?.terminal_view(ctx)?;
    terminal_view.update(ctx, |terminal_view, ctx| {
        if terminal_view.is_long_running() {
            return Err(OpError::new(
                "pane_busy",
                "a program is running in the pane; use pane.write to type into it",
            ));
        }
        let last = {
            let model = terminal_view.model.lock();
            state::last_command(&model)
        }
        .ok_or_else(|| OpError::not_found("no command has run in that pane"))?;
        if expect.as_deref().is_some_and(|expect| expect != last.shown) {
            return Err(OpError::new(
                "changed",
                "another command has run in the pane since",
            ));
        }
        terminal_view.execute_command_or_set_pending(&last.typed, ctx);
        Ok(json!({ "command": last.shown }))
    })
}

fn group_op(
    args: &Value,
    ctx: &mut Ctx,
    build: impl FnOnce(TabGroupId, &Value) -> Result<RemoteGroupOp, OpError>,
) -> OpResult {
    let group_id = parse_group_id(required_str(args, "group")?)?;
    let workspace = find_group(group_id, ctx)?;
    let op = build(group_id, args)?;
    apply_group_op(&workspace, op, ctx)
}

/// Pins the tab `tab`, or takes its pin away.
fn tab_pin(args: &Value, pinned: bool, ctx: &mut Ctx) -> OpResult {
    let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
    workspace
        .update(ctx, |workspace, ctx| {
            workspace.apply_remote_tab_pin(tab_index, pinned, ctx)
        })
        .map(|()| json!({}))
        .map_err(|message| OpError::new("tab_error", message))
}

/// Names the tab `tab`; with no `title`, or an empty one, the tab shows what
/// runs in it again. The control action `tab.rename` wants the window in front
/// and leaves the tab list as it was drawn; this one does neither.
fn tab_rename(args: &Value, ctx: &mut Ctx) -> OpResult {
    let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
    let title = optional_str(args, "title")?;
    workspace
        .update(ctx, |workspace, ctx| {
            workspace.apply_remote_tab_rename(tab_index, title.as_deref(), ctx)
        })
        .map(|()| json!({}))
        .map_err(|message| OpError::new("tab_error", message))
}

/// Most tabs one `layout.open` opens.
const MAX_LAYOUT_TABS: usize = 300;
const MAX_LAYOUT_COMMAND: usize = 4096;

/// Opens tabs a phone sends, taken from another Mac's tab list, in a new window, the way a
/// saved layout opens: tab groups, each tab's name, color, folder and command. Arguments:
/// `tabs` [{title?, group? (index into groups), color?, cwd?, command?}], `groups`
/// [{name?, color?, collapsed?, pinned?}], `name`? for the layout. A folder that is not on this
/// Mac is looked for under this Mac's home (`/Users/other/code` → `~/code`), else the tab
/// opens in the home folder.
fn layout_open(args: &Value, ctx: &mut Ctx) -> OpResult {
    use crate::launch_configs::launch_config::{
        CommandTemplate, LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate,
        WindowTemplate,
    };
    use warp_core::ui::theme::AnsiColorIdentifier;

    let tabs = args
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or_else(|| OpError::bad_request("tabs is required"))?;
    if tabs.is_empty() || tabs.len() > MAX_LAYOUT_TABS {
        return Err(OpError::bad_request(format!(
            "between 1 and {MAX_LAYOUT_TABS} tabs"
        )));
    }
    let groups = match args.get("groups") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(groups)) if groups.len() <= MAX_LAYOUT_TABS => groups.clone(),
        Some(_) => return Err(OpError::bad_request("groups must be a list")),
    };
    let text = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let color = |value: &Value| {
        value
            .get("color")
            .and_then(Value::as_str)
            .and_then(|name| AnsiColorIdentifier::from_str(name).ok())
    };
    let flag = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
    let tab_groups: Vec<TabGroupTemplate> = groups
        .iter()
        .map(|group| TabGroupTemplate {
            name: text(group, "name"),
            color: color(group),
            collapsed: flag(group, "collapsed"),
            pinned: flag(group, "pinned"),
        })
        .collect();
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let mut templates = Vec::with_capacity(tabs.len());
    for tab in tabs {
        let command = text(tab, "command");
        if let Some(command) = &command {
            if command.len() > MAX_LAYOUT_COMMAND || command.chars().any(char::is_control) {
                return Err(OpError::bad_request(
                    "a command is too long or has control characters",
                ));
            }
        }
        let cwd = layout_folder(text(tab, "cwd").as_deref(), &home);
        let group = tab
            .get("group")
            .and_then(Value::as_u64)
            .map(|index| index as usize)
            .filter(|index| *index < tab_groups.len());
        templates.push(TabTemplate {
            title: text(tab, "title"),
            layout: PaneTemplateType::PaneTemplate {
                cwd,
                commands: command
                    .map(|exec| vec![CommandTemplate { exec }])
                    .unwrap_or_default(),
                is_focused: None,
                pane_mode: PaneMode::Terminal,
                shell: None,
            },
            commands: Vec::new(),
            color: color(tab),
            group,
        });
    }
    let count = templates.len();
    let launch_config = LaunchConfig {
        name: text(args, "name").unwrap_or_else(|| "From another Mac".to_owned()),
        active_window_index: Some(0),
        windows: vec![WindowTemplate {
            active_tab_index: Some(0),
            tabs: templates,
            tab_groups,
        }],
    };
    ctx.dispatch_global_action(
        "root_view:open_launch_config",
        crate::root_view::OpenLaunchConfigArg {
            launch_config,
            ui_location: crate::server::telemetry::LaunchConfigUiLocation::Uri,
            open_in_active_window: false,
        },
    );
    Ok(json!({ "opened": count }))
}

/// Where a tab from another Mac opens here: its folder when this Mac has it, else the same
/// folder under this Mac's home, else the home folder.
fn layout_folder(cwd: Option<&str>, home: &std::path::Path) -> std::path::PathBuf {
    let Some(cwd) = cwd else {
        return home.to_path_buf();
    };
    let expanded = std::path::PathBuf::from(shellexpand::tilde(cwd).into_owned());
    if expanded.is_dir() {
        return expanded;
    }
    // /Users/<someone>/rest → <home>/rest
    let parts: Vec<_> = expanded.components().collect();
    if parts.len() > 3 && parts[1].as_os_str() == "Users" {
        let rest: std::path::PathBuf = parts[3..].iter().collect();
        let here = home.join(rest);
        if here.is_dir() {
            return here;
        }
    }
    home.to_path_buf()
}

/// Puts the tab `tab` right `before` or right `after` another tab of its
/// window. `group` names the group it belongs to there, null for none; left
/// out, it is the other tab's group.
fn tab_move(args: &Value, ctx: &mut Ctx) -> OpResult {
    let (workspace, tab_index) = find_tab(required_str(args, "tab")?, ctx)?;
    let (anchor, after) = match (optional_str(args, "before")?, optional_str(args, "after")?) {
        (Some(anchor), None) => (anchor, false),
        (None, Some(anchor)) => (anchor, true),
        _ => {
            return Err(OpError::bad_request("one of before and after is required"));
        }
    };
    let (anchor_workspace, anchor_index) = find_tab(&anchor, ctx)?;
    if anchor_workspace.id() != workspace.id() {
        return Err(OpError::new(
            "tab_error",
            "the two tabs are in different windows",
        ));
    }
    let group = match args.get("group") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(id)) => Some(Some(parse_group_id(id)?)),
        Some(_) => return Err(OpError::bad_request("group must be a group id or null")),
    };
    workspace
        .update(ctx, |workspace, ctx| {
            workspace.apply_remote_tab_move(tab_index, anchor_index, after, group, ctx)
        })
        .map(|()| json!({}))
        .map_err(|message| OpError::new("tab_error", message))
}

fn apply_group_op(workspace: &ViewHandle<Workspace>, op: RemoteGroupOp, ctx: &mut Ctx) -> OpResult {
    workspace
        .update(ctx, |workspace, ctx| {
            workspace.apply_remote_group_op(op, ctx)
        })
        .map(|created| json!({ "group": created.map(|group_id| group_id.0.to_string()) }))
        .map_err(|message| OpError::new("group_error", message))
}

fn workspaces(ctx: &mut Ctx) -> Vec<ViewHandle<Workspace>> {
    let window_ids = ctx.window_ids().collect::<Vec<_>>();
    window_ids
        .into_iter()
        .filter_map(|window_id| {
            ctx.views_of_type::<Workspace>(window_id)
                .and_then(|workspaces| workspaces.into_iter().next())
        })
        .collect()
}

fn find_tab(tab_id: &str, ctx: &mut Ctx) -> Result<(ViewHandle<Workspace>, usize), OpError> {
    for workspace in workspaces(ctx) {
        let index = workspace.read(ctx, |workspace, _| {
            workspace
                .tab_views()
                .position(|pane_group: &ViewHandle<PaneGroup>| {
                    pane_group.id().to_string() == tab_id
                })
        });
        if let Some(index) = index {
            return Ok((workspace, index));
        }
    }
    Err(OpError::not_found(format!("no tab with id {tab_id:?}")))
}

fn find_group(group_id: TabGroupId, ctx: &mut Ctx) -> Result<ViewHandle<Workspace>, OpError> {
    for workspace in workspaces(ctx) {
        if workspace.read(ctx, |workspace, _| {
            workspace.tab_groups.contains_key(&group_id)
        }) {
            return Ok(workspace);
        }
    }
    Err(OpError::not_found("no such tab group"))
}

fn parse_group_id(text: &str) -> Result<TabGroupId, OpError> {
    uuid::Uuid::from_str(text)
        .map(TabGroupId)
        .map_err(|_| OpError::bad_request("group is not a group id"))
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, OpError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::bad_request(format!("{key} is required")))
}

fn optional_str(args: &Value, key: &str) -> Result<Option<String>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(OpError::bad_request(format!("{key} must be text"))),
    }
}

#[cfg(test)]
mod layout_tests {
    use super::layout_folder;

    #[test]
    fn a_folder_from_another_mac_is_found_under_this_home() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Base/code")).unwrap();
        // Here as it is.
        let here = home.path().join("Base");
        assert_eq!(layout_folder(here.to_str(), home.path()), here);
        // Another user's home on the other Mac: the same folder under this home.
        assert_eq!(
            layout_folder(Some("/Users/someone-else/Base/code"), home.path()),
            home.path().join("Base/code")
        );
        // Nowhere here: the home folder.
        assert_eq!(
            layout_folder(Some("/Users/someone-else/nothing"), home.path()),
            home.path()
        );
        assert_eq!(
            layout_folder(Some("/opt/not-here"), home.path()),
            home.path()
        );
        assert_eq!(layout_folder(None, home.path()), home.path());
    }
}
