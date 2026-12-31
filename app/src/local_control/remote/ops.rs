//! Requests that run on the main thread and answer at once.

use std::str::FromStr as _;

use ::local_control::{ActionKind, PROTOCOL_VERSION, RequestEnvelope};
use base64::Engine as _;
use serde_json::{Value, json};
use warpui::{ModelContext, ViewHandle, WindowId};

use super::super::LocalControlBridge;
use super::keeper::memory;
use super::{OpError, OpResult, REMOTE_PROTOCOL_VERSION, Request, closing, layouts, state};
use crate::pane_group::{PaneGroup, PaneId};
use crate::terminal::TerminalView;
use crate::workspace::Workspace;
use crate::workspace::tab_group::TabGroupId;
use crate::workspace::view::remote_ops::RemoteGroupOp;

pub(super) type Ctx<'a> = ModelContext<'a, LocalControlBridge>;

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
    // Not called by itself: `pane.write` takes `once`, a name under which keys are typed a
    // single time however often they are sent.
    "pane.write.once",
    "pane.run",
    // Not called by itself either: `pane.run` takes `once` as well.
    "pane.run.once",
    "pane.rerun",
    "pane.detach",
    "pane.subscribe",
    "pane.unsubscribe",
    "pane.resize",
    "pane.restore",
    "agent.open",
    "agent.close",
    "agent.do",
    // Not called by itself: `agent.do` takes `confirm` with a model.
    "agent.do.confirm",
    // Nor this: with "say" it takes `once`, a name under which a message is sent a single time.
    "agent.do.once",
    // `say` is typed at the prompt of an agent that takes no message another way.
    "agent.do.say",
    // And "lead" says the words that make a session lead agents of its own (`agent::screen::LEAD`).
    "agent.do.lead",
    // "unlead" ends that: which sessions lead is remembered, and the list of sessions says it
    // (`agent::leads`).
    "agent.do.unlead",
    // Nor this: `agent.do` takes "restart" (see `agent::claude::restart`).
    "agent.restart",
    // What the agents do that a session started for itself, and the conversation of one of
    // them (`agent::claude::threads`). Only read.
    "agent.threads",
    "agent.thread",
    // The plan a session wrote for its person to look at (`agent::plan`). The list of sessions
    // says when it last changed (`plan`).
    "agent.plan",
    "agent.many",
    "agent.many.state",
    "agent.many.stop",
    "agent.addon",
    "client.note",
    // The tabs a person has starred, kept by the computer for every client (`favorites`). A
    // change is told to every connected client with the event `favorites`.
    "favorites",
    "favorites.add",
    "favorites.remove",
    "favorites.move",
    "favorites.rename",
    "favorites.merge",
    "chat.open",
    "chat.close",
    "chat.earlier",
    "chat.picture",
    "chat.file",
    "chat.step",
    "file.put",
    "push.register",
    "push.unregister",
    "push.get",
    "push.test",
    "push.seen",
    "push.activity",
    "route.register",
    "route.set",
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
    "tab.close",
    "layout.open",
    // Not called by itself: `layout.open` takes `into`, a window to open the tabs in.
    "layout.open.into",
    "window.close",
    "window.merge",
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
        // The connection answers it itself (`handle_request`), to know what the client was told.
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
        "group.close" => closing::group(args, ctx),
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
        "tab.close" => closing::tab(args, ctx),
        // The connection asks for it itself (`handle_request`), to tell the tabs of a new
        // window too; this is the same without them.
        "layout.open" => layout_open(args, ctx).map(|(answer, _)| answer),
        "window.close" => closing::window(args, ctx),
        "window.merge" => window_merge(args, ctx),
        other => Err(OpError::new(
            "unknown_op",
            format!("unknown operation {other:?}"),
        )),
    }
}

/// Made without the app's main thread: `serve_stream` answers it while the app is busy.
pub(super) fn hello() -> Value {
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
/// The request is built in process for a client the bridge already let in (a paired
/// phone, or a program on the socket while Scripting is on), so it needs no grant.
pub(super) fn control(bridge: &mut LocalControlBridge, args: &Value, ctx: &mut Ctx) -> OpResult {
    let action = required_str(args, "action")?;
    // A tab needs a window, and the app goes on without one when its last was closed.
    if action == "tab.create" && workspaces(ctx).is_empty() {
        return layout_open(&json!({ "name": "New Tab", "tabs": [{}] }), ctx)
            .map(|(answer, _)| answer);
    }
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
    let response = bridge.handle_in_process(request, ctx);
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
    // A phone whose connection died sends what it typed again over the next one, because it
    // cannot know whether the first try arrived. Under the same name it is typed once.
    let once = args.get("once").and_then(Value::as_str);
    if was_typed(once) {
        return Ok(json!({ "written": count, "again": true }));
    }
    write(&PaneRef::from_args(args)?, bytes, ctx)?;
    now_typed(once);
    Ok(json!({ "written": count }))
}

/// The names of what was typed with `once`, keys and commands, the newest [`TypedOnce::MOST`] of
/// them: a phone sends the same again within seconds or not at all.
#[derive(Default)]
pub(super) struct TypedOnce(std::collections::VecDeque<String>);

impl TypedOnce {
    pub(super) const MOST: usize = 256;
    /// Longer than any name a phone makes; a longer one is not remembered.
    pub(super) const LONGEST: usize = 128;

    fn knows(&self, name: &str) -> bool {
        self.0.iter().any(|known| known == name)
    }

    fn keep(&mut self, name: &str) {
        if name.is_empty() || name.len() > Self::LONGEST || self.knows(name) {
            return;
        }
        if self.0.len() == Self::MOST {
            self.0.pop_front();
        }
        self.0.push_back(name.to_owned());
    }
}

fn typed_once() -> &'static std::sync::Mutex<TypedOnce> {
    static TYPED: std::sync::OnceLock<std::sync::Mutex<TypedOnce>> = std::sync::OnceLock::new();
    TYPED.get_or_init(Default::default)
}

/// Whether something was typed under this name before.
fn was_typed(once: Option<&str>) -> bool {
    once.is_some_and(|name| typed_once().lock().is_ok_and(|typed| typed.knows(name)))
}

fn now_typed(once: Option<&str>) {
    if let (Some(name), Ok(mut typed)) = (once, typed_once().lock()) {
        typed.keep(name);
    }
}

/// Types into the program that runs in a pane.
pub(super) fn write(pane: &PaneRef, bytes: Vec<u8>, ctx: &mut Ctx) -> Result<(), OpError> {
    let terminal_view = pane.terminal_view(ctx)?;
    terminal_view.update(ctx, |terminal_view, ctx| {
        if !state::is_busy(terminal_view) {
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

/// Runs a command in a pane whose own shell waits. False while a program runs there.
pub(super) fn run_at_prompt(pane: &PaneRef, command: &str, ctx: &mut Ctx) -> Result<bool, OpError> {
    let terminal_view = pane.terminal_view(ctx)?;
    Ok(terminal_view.update(ctx, |terminal_view, ctx| {
        let waits = !state::is_busy(terminal_view);
        if waits {
            terminal_view.execute_command_or_set_pending(command, ctx);
        }
        waits
    }))
}

fn pane_run(args: &Value, ctx: &mut Ctx) -> OpResult {
    let command = required_str(args, "command")?.to_owned();
    if command.trim().is_empty() {
        return Err(OpError::bad_request("command is empty"));
    }
    // Sent again as keys are ([`pane_write`]). Asked before the pane is looked at: it may be busy
    // with this very command by then, or have closed with it.
    let once = args.get("once").and_then(Value::as_str);
    if was_typed(once) {
        return Ok(json!({ "again": true }));
    }
    let terminal_view = PaneRef::from_args(args)?.terminal_view(ctx)?;
    terminal_view.update(ctx, |terminal_view, ctx| {
        if state::is_busy(terminal_view) {
            return Err(OpError::new(
                "pane_busy",
                "a program is running in the pane; use pane.write to type into it",
            ));
        }
        terminal_view.execute_command_or_set_pending(&command, ctx);
        Ok(())
    })?;
    now_typed(once);
    Ok(json!({}))
}

/// Runs the pane's last command again: the one `state` reports as `last_command`.
/// The command itself stays on this side, so one that holds a secret is run as it
/// was typed while a viewer only ever sees it the way the pane shows it. With
/// `expect`, nothing runs when the last command is no longer the one the viewer saw.
///
/// A pane that has left a session of tmux, screen and the like is taken back into it, also where
/// the command itself would make another one. With `left`, that is what is asked for: into that
/// session or, for a tab with a name, into the one of its name.
fn pane_rerun(args: &Value, ctx: &mut Ctx) -> OpResult {
    let into = args
        .get("left")
        .and_then(Value::as_bool)
        .unwrap_or_default();
    let expect = args
        .get("expect")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let terminal_view = PaneRef::from_args(args)?.terminal_view(ctx)?;
    let terminal = terminal_view.id().to_string();
    terminal_view.update(ctx, |terminal_view, ctx| {
        if state::is_busy(terminal_view) {
            return Err(OpError::new(
                "pane_busy",
                "a program is running in the pane; use pane.write to type into it",
            ));
        }
        let last = {
            let model = terminal_view.model.lock();
            state::last_command(&model)
        };
        let about = last.as_ref().map(state::LastCommand::about_sessions);
        let left = memory::left(&terminal, about.as_ref());
        if into {
            let session = left
                .or_else(|| memory::of_its_name(&terminal, about.as_ref()))
                .ok_or_else(|| OpError::not_found("that session does not go on"))?;
            let told = session.back.clone();
            let typed = match &last {
                Some(last) => last.way_into(session),
                None => session.back,
            };
            terminal_view.execute_command_or_set_pending(&typed, ctx);
            return Ok(json!({ "command": told }));
        }
        let last = last.ok_or_else(|| OpError::not_found("no command has run in that pane"))?;
        let told = last.told(&terminal);
        if expect.as_deref().is_some_and(|expect| expect != told) {
            return Err(OpError::new(
                "changed",
                "another command has run in the pane since",
            ));
        }
        let typed = match left {
            Some(left) => last.way_into(left),
            None => last.again(&terminal),
        };
        terminal_view.execute_command_or_set_pending(&typed, ctx);
        Ok(json!({ "command": told }))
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

/// Puts the tabs of all windows into one, `into` or the one with the most tabs, and closes the
/// others. What runs in the tabs goes on. With `tidy`, a tab that only waits for a session that
/// another tab has gives that one its place (see `kept::twins`).
fn window_merge(args: &Value, ctx: &mut Ctx) -> OpResult {
    let all = workspaces(ctx);
    let into = match optional_str(args, "into")? {
        Some(wanted) => all
            .iter()
            .find(|workspace| workspace.window_id(ctx).to_string() == wanted),
        None => all
            .iter()
            .max_by_key(|workspace| workspace.read(ctx, |workspace, _| workspace.tabs.len())),
    }
    .cloned()
    .ok_or_else(|| OpError::new("not_found", "no such window"))?;
    let target = into.window_id(ctx);
    let mut moved = 0;
    for workspace in all {
        if workspace.id() == into.id() {
            continue;
        }
        let source = workspace.window_id(ctx);
        let tabs = workspace.update(ctx, |workspace, ctx| workspace.remote_give_away_tabs(ctx));
        moved += tabs.len();
        for tab in &tabs {
            ctx.transfer_view_tree_to_window(tab.view(), source, target);
        }
        into.update(ctx, |workspace, ctx| {
            workspace.remote_take_over_tabs(tabs, ctx)
        });
        workspace.update(ctx, |workspace, ctx| {
            workspace.close_window_for_content_transfer(ctx)
        });
    }
    let mut closed = 0;
    if args.get("tidy").and_then(Value::as_bool) == Some(true) {
        let state = into.read(ctx, |workspace, ctx| {
            super::state::workspace_state(workspace, ctx)
        });
        let twins = super::kept::twins(&state);
        closed = into.update(ctx, |workspace, ctx| {
            workspace.remote_replace_waiting_tabs(&twins, ctx)
        });
    }
    let tabs = into.read(ctx, |workspace, _| workspace.tabs.len());
    Ok(json!({ "moved": moved, "closed": closed, "tabs": tabs, "window": target.to_string() }))
}

/// The windows that were there before `layout.open` asked for a new one, by their ids. The new
/// window is made when the main thread is done with the request, so its tabs are not known in
/// the answer yet: [`tabs_of_new_window`] reads them afterwards.
pub(super) type WindowsBefore = Vec<String>;

/// Opens tabs a phone sends, taken from another Mac's tab list, the way a saved layout opens
/// (see `layouts::launch_config_from_args`): in a new window, or with `into` in a window that
/// is there (`"front"` for the one in front, or its id), beside the tabs it has.
///
/// The answer says how many tabs the layout has (`opened`) and which tabs they are now
/// (`tabs`, their ids in the order of the layout, and `window`). For a new window these two
/// are not known yet: `tabs` is empty, and what comes with the answer says which windows
/// there were.
pub(super) fn layout_open(
    args: &Value,
    ctx: &mut Ctx,
) -> Result<(Value, Option<WindowsBefore>), OpError> {
    let into = layouts::where_to(args).map_err(OpError::bad_request)?;
    let launch_config = layouts::launch_config_from_args(args).map_err(OpError::bad_request)?;
    let count = launch_config
        .windows
        .first()
        .map_or(0, |window| window.tabs.len());
    if let Some(room) = layouts::room_for_tabs().filter(|room| *room < count) {
        return Err(OpError::new(
            "no_room",
            format!("this computer has terminals left for {room} more tabs, not for {count}"),
        ));
    }
    let all = workspaces(ctx);
    let workspace = match &into {
        layouts::Where::NewWindow => None,
        // Without a window there is none in front: a new one, as without `into`.
        layouts::Where::Front => front_workspace(&all, ctx),
        layouts::Where::Window(wanted) => {
            let found = all
                .iter()
                .find(|workspace| workspace.window_id(ctx).to_string() == *wanted)
                .cloned();
            Some(found.ok_or_else(|| OpError::not_found("no such window"))?)
        }
    };
    let Some(workspace) = workspace else {
        let before: WindowsBefore = ctx.window_ids().map(|id| id.to_string()).collect();
        layouts::open_in_new_window(launch_config, ctx);
        return Ok((json!({ "opened": count, "tabs": [] }), Some(before)));
    };
    let Some(template) = launch_config.windows.into_iter().next() else {
        return Err(OpError::bad_request("no tabs"));
    };
    let window = workspace.window_id(ctx).to_string();
    let opened = workspace.update(ctx, |workspace, ctx| {
        workspace.remote_open_layout(template, ctx)
    });
    let tabs: Vec<String> = opened.iter().map(ToString::to_string).collect();
    Ok((
        json!({ "opened": count, "tabs": tabs, "window": window }),
        None,
    ))
}

/// The window in front that holds tabs (see `layouts::in_front`).
fn front_workspace(all: &[ViewHandle<Workspace>], ctx: &mut Ctx) -> Option<ViewHandle<Workspace>> {
    let windows: Vec<WindowId> = all
        .iter()
        .map(|workspace| workspace.window_id(ctx))
        .collect();
    let active = ctx.windows().active_window();
    let active_last = ctx.windows().frontmost_window_id();
    let ordered = ctx.windows().ordered_window_ids();
    let front = layouts::in_front(&windows, active, active_last, &ordered)?;
    let at = windows.iter().position(|window| *window == front)?;
    all.get(at).cloned()
}

/// The window that was not there `before`, and its tabs in the order they were made, which is
/// the order of the layout that opened it (see `Workspace::remote_open_layout`). `None` when
/// no window has come: the tabs are not known then, which is not to say that none opened.
pub(super) fn tabs_of_new_window(
    before: &[String],
    ctx: &mut Ctx,
) -> Option<(String, Vec<String>)> {
    for workspace in workspaces(ctx) {
        let window = workspace.window_id(ctx).to_string();
        if before.contains(&window) {
            continue;
        }
        let tabs = workspace.read(ctx, |workspace, _| {
            let now = workspace.tab_views().map(|tab| tab.id());
            crate::workspace::view::remote_ops::made_since(&[], now)
        });
        let tabs = tabs.iter().map(ToString::to_string).collect();
        return Some((window, tabs));
    }
    None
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

pub(super) fn find_tab(
    tab_id: &str,
    ctx: &mut Ctx,
) -> Result<(ViewHandle<Workspace>, usize), OpError> {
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
    // Words for a person: a phone that names a tab of before a restart shows them.
    Err(OpError::not_found("that tab is not open any more"))
}

pub(super) fn find_group(
    group_id: TabGroupId,
    ctx: &mut Ctx,
) -> Result<ViewHandle<Workspace>, OpError> {
    for workspace in workspaces(ctx) {
        if workspace.read(ctx, |workspace, _| {
            workspace.tab_groups.contains_key(&group_id)
        }) {
            return Ok(workspace);
        }
    }
    Err(OpError::not_found("no such tab group"))
}

pub(super) fn parse_group_id(text: &str) -> Result<TabGroupId, OpError> {
    uuid::Uuid::from_str(text)
        .map(TabGroupId)
        .map_err(|_| OpError::bad_request("group is not a group id"))
}

pub(super) fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, OpError> {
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
mod tests {
    use warpui::App;

    use super::*;
    use crate::workspace::view::tests::{initialize_app, mock_workspace};

    /// What `agent.do` takes beyond its first words is named, so that a client knows before it
    /// asks: to lead, and to lead no longer.
    #[test]
    fn hello_names_what_a_session_can_be_told() {
        for name in ["agent.do.say", "agent.do.lead", "agent.do.unlead"] {
            assert!(OPERATIONS.contains(&name), "{name}");
        }
        let mut names = OPERATIONS.to_vec();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), OPERATIONS.len(), "a name stands there twice");
    }

    /// A command whose answer was lost with the connection is sent again under the same name. It
    /// does not run a second time, also when the pane is busy with it by then, or is gone.
    #[test]
    fn a_command_that_is_sent_again_runs_once() {
        App::test((), |mut app| async move {
            initialize_app(&mut app);
            let bridge = app.add_singleton_model(LocalControlBridge::new);
            let workspace = mock_workspace(&mut app);
            let (tab, terminal) = workspace.update(&mut app, |workspace, ctx| {
                workspace.add_terminal_tab(false, ctx);
                let pane_group = workspace.tabs[1].pane_group.clone();
                let pane_id = pane_group.as_ref(ctx).focused_pane_id(ctx);
                let terminal = pane_group
                    .as_ref(ctx)
                    .terminal_view_from_pane_id(pane_id, ctx)
                    .expect("a terminal");
                (pane_group.id().to_string(), terminal)
            });
            let run = |tab: &str, once: &str, app: &mut App| {
                let args = json!({ "tab": tab, "command": "make", "once": once });
                bridge
                    .update(app, |_, ctx| pane_run(&args, ctx))
                    .map_err(|error| error.code)
            };
            assert_eq!(run(&tab, "MAPLE-run-1", &mut app), Ok(json!({})));
            terminal.update(&mut app, |terminal, _| {
                terminal
                    .model
                    .lock()
                    .simulate_long_running_block("make", "");
            });
            let again = json!({ "again": true });
            assert_eq!(run(&tab, "MAPLE-run-1", &mut app), Ok(again.clone()));
            assert_eq!(run("gone", "MAPLE-run-1", &mut app), Ok(again));
            // Another name is another command. One that did not run may be sent again.
            assert_eq!(run(&tab, "MAPLE-run-2", &mut app), Err("pane_busy"));
            assert_eq!(run(&tab, "MAPLE-run-2", &mut app), Err("pane_busy"));
        });
    }

    /// What a phone sends again under the same name is known; the oldest names go first, and
    /// a name that is empty or absurdly long is not remembered at all.
    #[test]
    fn what_was_typed_once_is_known_by_its_name() {
        let mut typed = TypedOnce::default();
        assert!(!typed.knows("FERN-1"));
        typed.keep("FERN-1");
        typed.keep("FERN-1");
        assert!(typed.knows("FERN-1"));
        assert_eq!(typed.0.len(), 1);
        typed.keep("");
        typed.keep(&"x".repeat(TypedOnce::LONGEST + 1));
        assert_eq!(typed.0.len(), 1);
        for number in 0..TypedOnce::MOST {
            typed.keep(&format!("PINE-{number}"));
        }
        assert_eq!(typed.0.len(), TypedOnce::MOST);
        assert!(!typed.knows("FERN-1"), "the oldest name goes first");
        assert!(typed.knows("PINE-0"));
    }
}
