//! Layouts: a window's tabs as they can be opened again, on this Mac or another one, with
//! their tab groups, names, colors, folders and the commands they run. The phone sends one
//! with `layout.open`; the tab panel's Layouts menu saves the window's own as a launch
//! configuration.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;

use serde_json::{Value, json};
use warp_core::ui::theme::AnsiColorIdentifier;
use warpui::AppContext;

use super::keeper::memory::{self, Says};
use crate::launch_configs::launch_config::{
    CommandTemplate, LaunchConfig, PaneMode, PaneTemplateType, TabGroupTemplate, TabTemplate,
    WindowTemplate,
};
use crate::workspace::Workspace;

/// Most tabs one layout opens.
const MAX_LAYOUT_TABS: usize = 300;
const MAX_LAYOUT_COMMAND: usize = 4096;

/// Terminals that are left for other programs when a layout opens.
const ROOM_LEFT: usize = 20;

/// How many more tabs this computer has terminals for. A tab that gets none shows an error and
/// nothing else, and then no other program gets one either. `None` when the system does not say.
pub(super) fn room_for_tabs() -> Option<usize> {
    let number = |text: String| text.trim().parse::<usize>().ok();
    let (most, used) = if cfg!(target_os = "macos") {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.tty.ptmx_max"])
            .output()
            .ok()?;
        // Each one in use has a device: ttys000, ttys001, ...
        let used = std::fs::read_dir("/dev")
            .ok()?
            .flatten()
            .filter(|entry| {
                let name = entry.file_name();
                name.to_str()
                    .and_then(|name| name.strip_prefix("ttys"))
                    .is_some_and(|rest| rest.len() >= 3 && rest.bytes().all(|b| b.is_ascii_digit()))
            })
            .count();
        (number(String::from_utf8(output.stdout).ok()?)?, used)
    } else {
        let kept = |name: &str| {
            std::fs::read_to_string(format!("/proc/sys/kernel/pty/{name}"))
                .ok()
                .and_then(number)
        };
        (kept("max")?, kept("nr")?)
    };
    Some(most.saturating_sub(used).saturating_sub(ROOM_LEFT))
}

/// A layout as `layout.open` takes it: `tabs` [{title?, group? (index into groups), color?,
/// cwd?, command?, pinned?}], `groups` [{name?, color?, collapsed?, pinned?}], `name`?. A folder that is
/// not on this Mac is looked for under this Mac's home (`/Users/other/code` → `~/code`), else
/// the tab opens in the home folder.
pub(crate) fn launch_config_from_args(args: &Value) -> Result<LaunchConfig, String> {
    if args["tabs"]
        .as_array()
        .is_some_and(|tabs| tabs.len() > MAX_LAYOUT_TABS)
    {
        return Err(format!("between 1 and {MAX_LAYOUT_TABS} tabs"));
    }
    launch_config_of_any_size(args)
}

/// A window of this computer as it was (`state::workspace_state`), however many tabs it had,
/// with the tab in front that was in front.
pub(super) fn launch_config_to_reopen(window: &Value) -> Result<LaunchConfig, String> {
    let (args, _, _) = args_from_window_state(window, "Open tabs");
    let mut config = launch_config_of_any_size(&args)?;
    // Tabs without a terminal are not opened again: counted without them.
    let terminal = |tab: &&Value| {
        tab["panes"]
            .as_array()
            .is_some_and(|panes| panes.iter().any(|pane| pane["terminal"] == true))
    };
    let front = window["tabs"].as_array().and_then(|tabs| {
        tabs.iter()
            .filter(terminal)
            .position(|tab| tab["active"] == true)
    });
    for window in &mut config.windows {
        window.active_tab_index = Some(front.unwrap_or(0));
    }
    Ok(config)
}

fn launch_config_of_any_size(args: &Value) -> Result<LaunchConfig, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    launch_config_from_args_in(args, &home)
}

fn launch_config_from_args_in(args: &Value, home: &Path) -> Result<LaunchConfig, String> {
    let tabs = args
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or("tabs is required")?;
    if tabs.is_empty() {
        return Err("no tabs".to_owned());
    }
    let groups = match args.get("groups") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(groups)) if groups.len() <= tabs.len().max(MAX_LAYOUT_TABS) => {
            groups.clone()
        }
        Some(_) => return Err("groups must be a list".to_owned()),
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
    let mut templates = Vec::with_capacity(tabs.len());
    for tab in tabs {
        let command = text(tab, "command");
        if let Some(command) = &command {
            if !opens_with(command) {
                return Err("a command is too long or has control characters".to_owned());
            }
        }
        let group = tab
            .get("group")
            .and_then(Value::as_u64)
            .map(|index| index as usize)
            .filter(|index| *index < tab_groups.len());
        templates.push(TabTemplate {
            title: text(tab, "title"),
            layout: PaneTemplateType::PaneTemplate {
                cwd: layout_folder(text(tab, "cwd").as_deref(), home),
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
            pinned: group.is_none() && flag(tab, "pinned"),
        });
    }
    Ok(LaunchConfig {
        name: text(args, "name").unwrap_or_else(|| "From another computer".to_owned()),
        active_window_index: Some(0),
        windows: vec![WindowTemplate {
            active_tab_index: Some(0),
            tabs: templates,
            tab_groups,
        }],
    })
}

/// Whether a tab can be opened with this command: one line, and not too long.
fn opens_with(command: &str) -> bool {
    command.len() <= MAX_LAYOUT_COMMAND && !command.chars().any(char::is_control)
}

/// Where a tab from another Mac opens here: its folder when this Mac has it, else the same
/// folder under this Mac's home, else the home folder.
fn layout_folder(cwd: Option<&str>, home: &Path) -> PathBuf {
    let Some(cwd) = cwd else {
        return home.to_path_buf();
    };
    let expanded = PathBuf::from(shellexpand::tilde(cwd).into_owned());
    if expanded.is_dir() {
        return expanded;
    }
    // /Users/<someone>/rest → <home>/rest
    let parts: Vec<_> = expanded.components().collect();
    if parts.len() > 3 && parts[1].as_os_str() == "Users" {
        let rest: PathBuf = parts[3..].iter().collect();
        let here = home.join(rest);
        if here.is_dir() {
            return here;
        }
    }
    home.to_path_buf()
}

/// Where `layout.open` opens its tabs: what its argument `into` says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Where {
    /// In a new window: without the argument, as it always was.
    NewWindow,
    /// In the window in front, `"front"`. A new window when there is none.
    Front,
    /// In the window with this id (from `state`).
    Window(String),
}

/// Reads `into` of `layout.open`.
pub(super) fn where_to(args: &Value) -> Result<Where, String> {
    match args.get("into") {
        None | Some(Value::Null) => Ok(Where::NewWindow),
        Some(Value::String(into)) if into == "front" => Ok(Where::Front),
        Some(Value::String(into)) if !into.trim().is_empty() => Ok(Where::Window(into.clone())),
        Some(_) => Err("into is \"front\" or the id of a window".to_owned()),
    }
}

/// The window in front, of the `windows` that hold tabs: the active one; with the app in the
/// background, as it mostly is when a phone asks, the one that was active last; else the one
/// the system has in front (`ordered`, front to back); else any of them. `None` only when
/// there is no such window at all.
pub(super) fn in_front<W: Copy + PartialEq>(
    windows: &[W],
    active: Option<W>,
    active_last: Option<W>,
    ordered: &[W],
) -> Option<W> {
    let holds = |window: &W| windows.contains(window);
    active
        .filter(holds)
        .or_else(|| active_last.filter(holds))
        .or_else(|| ordered.iter().copied().find(holds))
        .or_else(|| windows.first().copied())
}

/// What `root_view:open_launch_config` takes to open a layout in a new window.
pub(crate) fn open_arg(launch_config: LaunchConfig) -> crate::root_view::OpenLaunchConfigArg {
    crate::root_view::OpenLaunchConfigArg {
        launch_config,
        ui_location: crate::server::telemetry::LaunchConfigUiLocation::Uri,
        open_in_active_window: false,
    }
}

pub(crate) fn open_in_new_window(
    launch_config: LaunchConfig,
    ctx: &mut warpui::ModelContext<super::super::LocalControlBridge>,
) {
    ctx.dispatch_global_action("root_view:open_launch_config", open_arg(launch_config));
}

/// A window's tabs as `layout.open` arguments, from the window's state as the phone sees it
/// (`state::workspace_state`): per tab its given name, color, group, the folder of its
/// focused terminal pane and the command running there. A tab at its prompt opens at its
/// prompt; a command with a hidden secret is left out, and one no tab can be opened with
/// (`opens_with`), such as a loop typed in several lines: one such tab must not keep all the
/// others of its window from being opened. Also how many tabs there are, and in how many a
/// program runs.
pub(crate) fn args_from_window_state(window: &Value, name: &str) -> (Value, usize, usize) {
    let empty = Vec::new();
    let all_groups = window["groups"].as_array().unwrap_or(&empty);
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut groups = Vec::new();
    let mut tabs = Vec::new();
    let mut running = 0;
    for tab in window["tabs"].as_array().unwrap_or(&empty) {
        let panes: Vec<&Value> = tab["panes"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter(|pane| pane["terminal"].as_bool() == Some(true))
            .collect();
        let Some(pane) = panes
            .iter()
            .find(|pane| pane["focused"].as_bool() == Some(true))
            .or_else(|| panes.first())
        else {
            continue;
        };
        let mut value = json!({});
        if let Some(title) = tab["custom_title"]
            .as_str()
            .filter(|title| !title.is_empty())
        {
            value["title"] = json!(title);
        }
        if let Some(color) = tab["color"].as_str() {
            value["color"] = json!(color);
        }
        if let Some(cwd) = pane["cwd"].as_str() {
            value["cwd"] = json!(cwd);
        }
        if tab["pinned"].as_bool() == Some(true) {
            value["pinned"] = json!(true);
        }
        if pane["busy"].as_bool() == Some(true) {
            running += 1;
        }
        if pane["running_command_secret"].as_bool() != Some(true) {
            let command = pane["running_command"].as_str();
            if let Some(command) = command.filter(|command| opens_with(command)) {
                value["command"] = json!(command);
            }
        }
        if let Some(group_id) = tab["group"].as_str() {
            let at = match index.get(group_id) {
                Some(at) => Some(*at),
                None => all_groups
                    .iter()
                    .find(|group| group["id"].as_str() == Some(group_id))
                    .map(|group| {
                        let mut kept = json!({
                            "collapsed": group["collapsed"],
                            "pinned": group["pinned"],
                        });
                        if let Some(name) = group["name"].as_str() {
                            kept["name"] = json!(name);
                        }
                        if let Some(color) = group["color"].as_str() {
                            kept["color"] = json!(color);
                        }
                        groups.push(kept);
                        index.insert(group_id.to_owned(), groups.len() - 1);
                        groups.len() - 1
                    }),
            };
            if let Some(at) = at {
                value["group"] = json!(at);
            }
        }
        tabs.push(value);
    }
    let total = tabs.len();
    (
        json!({ "name": name, "groups": groups, "tabs": tabs }),
        total,
        running,
    )
}

/// The name a layout gets unless it is given one: the Mac, how many tabs and how many of them
/// run a program, and when. The phone names its layouts the same way.
pub(crate) fn default_name(
    mac: &str,
    total: usize,
    running: usize,
    when: chrono::DateTime<chrono::Local>,
) -> String {
    let tabs = if total == 1 { "tab" } else { "tabs" };
    format!(
        "{mac} · {total} {tabs}, {running} running · {}",
        when.format("%b %-d, %H:%M")
    )
}

/// Whether a pane's last line says its session goes on elsewhere: tmux's, screen's or another
/// keeper's word that its client was detached, or ssh's and mosh's that the connection ended.
/// Running the pane's last command again takes it back into the session, and where that would make
/// another one it is known what does (`keeper::memory`). The phone reads the same lines
/// (`Rerun.swift`).
pub(crate) fn left_session(line: &str) -> bool {
    left_a_session(line) || connection_ended(line)
}

/// What a last line says about the session that was in a pane.
pub(crate) fn says(line: &str) -> Says {
    if connection_ended(line) || line.to_ascii_lowercase().contains("resume with ") {
        Says::TheWay
    } else if left_a_session(line) {
        Says::Left(session_named(line).map(str::to_owned))
    } else {
        Says::Nothing
    }
}

/// A keeper's word that its client was detached.
fn left_a_session(line: &str) -> bool {
    let line = line.trim();
    // screen: "[detached]", "[remote detached from 22.api]", "[power detached]".
    let said = line
        .strip_prefix('[')
        .and_then(|line| line.strip_suffix(']'));
    let said = said.map(|said| {
        said.trim_start_matches("remote ")
            .trim_start_matches("power ")
    });
    if said.is_some_and(|said| {
        said == "detached"
            || said.starts_with("detached from ")
            || (said.starts_with("detached (from session ") && said.ends_with(')'))
            || (said.starts_with("atch: session ") && said.contains(" detached after "))
    }) {
        return true;
    }
    line == "Session detached"
        || line.starts_with("Session was detached from this client")
        || line == "herdr: detached from server"
        || (line.starts_with("abduco: ") && line.ends_with(": detached"))
}

/// The way to another computer or to the server of tmux ended.
fn connection_ended(line: &str) -> bool {
    let line = line.trim();
    if matches!(line, "[mosh is exiting.]" | "[lost server]" | "[lost tty]") {
        return true;
    }
    (line.starts_with("Connection to ")
        && (line.ends_with(" closed.") || line.ends_with(" closed by remote host.")))
        // ssh's own words when the connection broke, not any program's SIGPIPE: a
        // `deploy | head` that ends with "Broken pipe" is not run again.
        || line.starts_with("client_loop: send disconnect: Broken pipe")
        || line.starts_with("packet_write_wait: Connection to ")
        || line.starts_with("Write failed: Broken pipe")
        || line.starts_with("mosh: Last contact")
}

/// The name a tab keeps after its session went on elsewhere, from the last line of the command
/// that was in it and the title it had while that ran: the session tmux names, else that title;
/// for a line that says how to resume, what the command names. The shell has put its folder in
/// the title by then, which says nothing about the tab.
pub(crate) fn left_name(line: &str, title: &str) -> Option<String> {
    let line = line.trim();
    let title = title.trim();
    let name = if let Some(session) = session_named(line) {
        // tmux writes some characters of a name as "_": the title has them.
        let written: String = title
            .chars()
            .map(|c| if matches!(c, '.' | ':') { '_' } else { c })
            .collect();
        if written == session { title } else { session }
    } else if left_session(line) {
        title
    } else {
        let at = line.to_ascii_lowercase().find("resume with ")?;
        line.get(at + "resume with ".len()..)?
            .trim_end_matches('.')
            .split_whitespace()
            .filter(|word| !word.starts_with('-'))
            .skip(1)
            .last()?
    };
    // A session's bare id is no name.
    let id = name.len() >= 32 && name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    (!name.is_empty() && !id).then(|| name.to_owned())
}

/// The session that such a line names.
fn session_named(line: &str) -> Option<&str> {
    let line = line.trim();
    line.strip_prefix("[detached (from session ")
        .and_then(|rest| rest.strip_suffix(")]"))
        .or_else(|| line.strip_prefix("abduco: ")?.strip_suffix(": detached"))
        .or_else(|| {
            let (_, said) = line.strip_suffix(']')?.split_once("detached from ")?;
            // screen puts the number of its process in front.
            let (number, name) = said.split_once('.').unwrap_or(("", said));
            let numbered = number.bytes().all(|b| b.is_ascii_digit());
            Some(if numbered { name } else { said })
        })
}

/// Runs the last command again in each of these terminals that sits at its prompt after its
/// session went on elsewhere (`left_session`). Answers how many.
pub(crate) fn reattach(
    views: Vec<warpui::ViewHandle<crate::terminal::TerminalView>>,
    ctx: &mut warpui::ViewContext<Workspace>,
) -> usize {
    let mut count = 0;
    for view in views {
        let typed = {
            let terminal_view = view.as_ref(ctx);
            if super::state::is_busy(terminal_view) {
                continue;
            }
            let model = terminal_view.model.lock();
            let Some(last) = super::state::last_command(&model) else {
                continue;
            };
            match memory::left(&view.id().to_string(), Some(&last.about_sessions())) {
                Some(left) => last.way_into(left),
                None if left_session(&last.last_line) => last.typed,
                None => continue,
            }
        };
        view.update(ctx, |terminal_view, ctx| {
            terminal_view.execute_command_or_set_pending(&typed, ctx)
        });
        count += 1;
    }
    count
}

/// A file name for a layout's name: letters, digits, spaces, dots, commas and hyphens.
fn file_name_for(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '.' | ',' | '-' | '_') {
                c
            } else {
                ' '
            }
        })
        .collect();
    let cleaned = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        "Layout".to_owned()
    } else {
        cleaned
    }
}

/// Saves the tabs of `workspace`'s window as a launch configuration named after the Mac, the
/// tab counts and the time. Answers the name it got.
#[cfg(feature = "local_fs")]
pub(crate) fn save_window_layout(
    workspace: &Workspace,
    ctx: &AppContext,
) -> Result<String, String> {
    let window = super::state::workspace_state(workspace, ctx);
    let (_, total, running) = args_from_window_state(&window, "");
    if total == 0 {
        return Err("This window has no terminal tabs to save.".to_owned());
    }
    let mac = super::phone::mac_name();
    let name = default_name(&mac, total, running, chrono::Local::now());
    let (args, _, _) = args_from_window_state(&window, &name);
    let launch_config = launch_config_from_args(&args)?;
    let base = file_name_for(&name);
    let mut attempt = 1;
    loop {
        let file_name = if attempt == 1 {
            base.clone()
        } else {
            format!("{base} {attempt}")
        };
        match crate::user_config::WarpConfig::save_new_launch_config(
            file_name,
            launch_config.clone(),
        ) {
            Ok(_) => return Ok(name),
            Err(error) if error.to_string().contains("File already exists") && attempt < 20 => {
                attempt += 1;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn where_a_layout_opens() {
        let tabs = json!([{}]);
        // Without `into` it is a new window, as for a phone that does not know of it.
        assert_eq!(where_to(&json!({ "tabs": tabs })), Ok(Where::NewWindow));
        assert_eq!(
            where_to(&json!({ "tabs": tabs, "into": null })),
            Ok(Where::NewWindow)
        );
        assert_eq!(
            where_to(&json!({ "tabs": tabs, "into": "front" })),
            Ok(Where::Front)
        );
        assert_eq!(
            where_to(&json!({ "tabs": tabs, "into": "7" })),
            Ok(Where::Window("7".to_owned()))
        );
        // Not guessed at.
        assert!(where_to(&json!({ "into": 7 })).is_err());
        assert!(where_to(&json!({ "into": "" })).is_err());
        assert!(where_to(&json!({ "into": true })).is_err());
    }

    #[test]
    fn the_window_in_front() {
        // Windows 1, 2 and 3 hold tabs; 9 is a window without (settings, say).
        let windows = [1, 2, 3];
        // The active one.
        assert_eq!(in_front(&windows, Some(2), Some(3), &[3, 2, 1]), Some(2));
        // The app is in the background: the one that was active last.
        assert_eq!(in_front(&windows, None, Some(3), &[1, 2, 3]), Some(3));
        // A window without tabs is not it, though it is the active one.
        assert_eq!(in_front(&windows, Some(9), Some(9), &[9, 2, 1]), Some(2));
        // The system does not say the order: any window with tabs.
        assert_eq!(in_front(&windows, None, None, &[]), Some(1));
        // No window holds tabs: none is in front, and a new one is opened.
        assert_eq!(in_front::<u32>(&[], Some(9), Some(9), &[9]), None);
        assert_eq!(in_front::<u32>(&[], None, None, &[]), None);
    }

    #[test]
    fn a_folder_from_another_mac_is_found_under_this_home() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("Code/code")).unwrap();
        let here = home.path().join("Code");
        assert_eq!(layout_folder(here.to_str(), home.path()), here);
        assert_eq!(
            layout_folder(Some("/Users/someone-else/Code/code"), home.path()),
            home.path().join("Code/code")
        );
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

    #[test]
    fn a_window_becomes_a_layout_with_only_running_commands() {
        let window = json!({
            "groups": [{"id": "g1", "name": "Agents", "color": "green", "collapsed": false, "pinned": true}],
            "tabs": [
                {"custom_title": "FERN", "group": "g1", "color": "blue",
                 "panes": [{"terminal": true, "focused": true, "busy": true, "cwd": "/Users/a/Code", "running_command": "wk FERN"}]},
                {"title": "zsh",
                 "panes": [{"terminal": true, "focused": true, "busy": false, "cwd": "/Users/a/code", "last_command": "rm -rf build"}]},
                {"custom_title": "DB",
                 "panes": [{"terminal": true, "focused": true, "busy": true, "cwd": "/", "running_command": "psql ****", "running_command_secret": true}]},
                {"panes": [{"terminal": false, "focused": true}]}
            ]
        });
        let (args, total, running) = args_from_window_state(&window, "Trip");
        assert_eq!((total, running), (3, 2));
        assert_eq!(args["groups"][0]["name"], "Agents");
        assert_eq!(args["tabs"][0]["command"], "wk FERN");
        assert_eq!(args["tabs"][0]["group"], 0);
        assert_eq!(args["tabs"][0]["title"], "FERN");
        assert!(args["tabs"][1].get("command").is_none());
        assert!(args["tabs"][1].get("title").is_none());
        assert!(args["tabs"][2].get("command").is_none());

        let home = tempfile::tempdir().unwrap();
        let config = launch_config_from_args_in(&args, home.path()).unwrap();
        assert_eq!(config.name, "Trip");
        assert_eq!(config.windows[0].tabs.len(), 3);
        assert_eq!(config.windows[0].tab_groups.len(), 1);
        assert_eq!(config.windows[0].tabs[0].group, Some(0));
    }

    #[test]
    fn a_pinned_tab_stays_pinned_in_the_layout_of_its_window() {
        let pane = json!([{"terminal": true, "focused": true, "busy": false, "cwd": "/"}]);
        let window = json!({
            "groups": [{"id": "g1", "name": "Agents", "pinned": true}],
            "tabs": [
                {"custom_title": "FERN", "pinned": true, "panes": pane},
                {"custom_title": "PINE", "pinned": false, "panes": pane},
                {"custom_title": "MAPLE", "group": "g1", "pinned": true, "panes": pane},
            ]
        });
        let (args, _, _) = args_from_window_state(&window, "Open tabs");
        assert_eq!(args["tabs"][0]["pinned"], true);
        assert!(args["tabs"][1].get("pinned").is_none());

        let home = tempfile::tempdir().unwrap();
        let config = launch_config_from_args_in(&args, home.path()).unwrap();
        let pinned: Vec<bool> = config.windows[0].tabs.iter().map(|tab| tab.pinned).collect();
        // A tab of a group is pinned through its group, never by itself.
        assert_eq!(pinned, [true, false, false]);
        assert!(config.windows[0].tab_groups[0].pinned);

        let reopened = launch_config_to_reopen(&window).unwrap();
        assert!(reopened.windows[0].tabs[0].pinned);
    }

    #[test]
    fn lines_of_a_session_that_goes_on_elsewhere() {
        assert!(left_session("[detached (from session FERN)]"));
        assert!(left_session("  [detached]  "));
        assert!(left_session("[mosh is exiting.]"));
        assert!(left_session("Connection to studio closed."));
        assert!(left_session("Connection to studio closed by remote host."));
        for line in [
            "[detached from 22.api]",
            "[remote detached]",
            "[remote power detached from 22.api]",
            "[detached from work]",
            "[atch: session 'work' detached after 3m 2s]",
            "Session detached",
            "Session was detached from this client (possibly because another client connected)",
            "herdr: detached from server",
        ] {
            assert!(left_session(line), "{line}");
        }
        for line in [
            "[screen is terminating]",
            "Bye from Zellij!",
            "[EOF - dtach terminating]",
            "[session work ended]",
        ] {
            assert!(!left_session(line), "{line}");
        }
        assert_eq!(
            left_name("[detached from 22.api]", "~").as_deref(),
            Some("api")
        );
        assert_eq!(
            left_name("[remote detached from 22.my.api]", "~").as_deref(),
            Some("my.api")
        );
        assert_eq!(
            left_name("[detached from v1.work]", "~").as_deref(),
            Some("v1.work")
        );
        assert!(!left_session("[exited]"));
        assert!(!left_session("done"));
        assert!(left_session("client_loop: send disconnect: Broken pipe"));
        assert!(!left_session(
            "deploy.sh: line 3: echo: write error: Broken pipe"
        ));
        assert!(!left_session(""));
    }

    #[test]
    fn a_tab_keeps_the_name_of_the_session_it_left() {
        let name = |line: &str, title: &str| left_name(line, title);
        let some = |name: &str| Some(name.to_owned());
        assert_eq!(
            name("[detached (from session USAGE)]", "USAGE"),
            some("USAGE")
        );
        assert_eq!(name("[detached (from session USAGE)]", ""), some("USAGE"));
        assert_eq!(
            name("[detached (from session 11x_ai)]", "11x.ai"),
            some("11x.ai")
        );
        assert_eq!(
            name("[detached (from session work)]", "vim notes"),
            some("work")
        );
        assert_eq!(name("[mosh is exiting.]", "REED"), some("REED"));
        assert_eq!(name("Connection to studio closed.", "REED"), some("REED"));
        assert_eq!(name("Connection to studio closed.", ""), None);
        assert_eq!(name("idle. resume with wk PINE", "~/Code"), some("PINE"));
        assert_eq!(
            name("idle. resume with wk PINE -op", "~/Code"),
            some("PINE")
        );
        assert_eq!(name("Resume with tmux attach -t work.", ""), some("work"));
        assert_eq!(
            name(
                "resume with claude --resume 0cf8fd38-3e6b-49d2-a58f-d901af602c29",
                ""
            ),
            None
        );
        assert_eq!(name("resume with claude", ""), None);
        // Something else ran since: the tab is named as always.
        assert_eq!(name("done", "USAGE"), None);
        assert_eq!(name("", "USAGE"), None);
    }

    #[test]
    fn there_is_room_for_some_tabs() {
        let room = room_for_tabs().expect("the system says how many terminals it has");
        assert!(room < 1_000_000);
    }

    #[test]
    fn bad_layouts_are_refused() {
        let home = Path::new("/");
        assert!(launch_config_from_args_in(&json!({}), home).is_err());
        assert!(launch_config_from_args_in(&json!({"tabs": []}), home).is_err());
        assert!(launch_config_from_args_in(&json!({"tabs": [{"command": "a\nb"}]}), home).is_err());
    }

    #[test]
    fn names_and_file_names() {
        use chrono::TimeZone as _;
        let when = chrono::Local
            .with_ymd_and_hms(2026, 12, 21, 1, 41, 0)
            .unwrap();
        assert_eq!(
            default_name("Studio", 34, 12, when),
            "Studio · 34 tabs, 12 running · Dec 21, 01:41"
        );
        assert_eq!(
            default_name("Mac", 1, 0, when),
            "Mac · 1 tab, 0 running · Dec 21, 01:41"
        );
        assert_eq!(
            file_name_for("Studio · 34 tabs, 12 running · Dec 21, 01:41"),
            "Studio 34 tabs, 12 running Dec 21, 01 41"
        );
        assert_eq!(file_name_for("/:/"), "Layout");
    }
}
