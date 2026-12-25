//! The tabs as they are, kept while the app runs and opened again when it starts (setting
//! `general.reopen_tabs`): windows, order, names, colors, tab groups, folders, and in every tab
//! the command that ran there. The app's own restoring brings the panes and their text back,
//! but no program; here a tab that was in a session is in it again.
//!
//! Kept in one file for this computer only, the state as a phone sees it: what is open now
//! counts, not a layout saved some day.

use std::fs;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use warpui::r#async::Timer;
use warpui::{AppContext, Entity, ModelContext, SingletonEntity};

use super::keeper::{self, memory};
use super::{layouts, shown};
use crate::terminal::general_settings::GeneralSettings;
use crate::workspace::Workspace;

/// How often the tabs are kept while the app runs: it may be stopped without quitting.
const KEEP_EVERY: Duration = Duration::from_secs(10);
/// After the start the tabs are still opening and their programs starting: what is seen then
/// is not what the person left, and does not replace it.
const SETTLED_AFTER: Duration = Duration::from_secs(120);
const FILE: &str = "open-tabs.json";

/// What the app opens when it starts (Settings, Features, "On startup").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnStartup {
    NewTab,
    Continue,
    Layout,
}

impl OnStartup {
    pub(crate) const ALL: [Self; 3] = [Self::NewTab, Self::Continue, Self::Layout];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::NewTab => "new_tab",
            Self::Continue => "continue",
            Self::Layout => "layout",
        }
    }

    pub(crate) fn chosen(ctx: &AppContext) -> Self {
        let settings = GeneralSettings::as_ref(ctx);
        Self::of(
            &settings.on_startup,
            *settings.reopen_tabs || *settings.restore_session,
        )
    }

    /// Not chosen yet, it is what the older switches said.
    fn of(name: &str, continued: bool) -> Self {
        Self::ALL
            .into_iter()
            .find(|choice| choice.name() == name)
            .unwrap_or(if continued {
                Self::Continue
            } else {
                Self::NewTab
            })
    }

    /// Whether the app's own restoring (panes and their text, no programs) is what continues.
    pub(crate) fn restores(self, run_again: bool) -> bool {
        self == Self::Continue && !run_again
    }
}

/// What this start opened, for `launch`.
pub(crate) enum Started {
    /// Windows were opened, or a new tab is wanted: nothing is restored.
    Done,
    /// The app's own restoring is asked for.
    Restore,
}

pub(crate) fn start(ctx: &mut AppContext) -> Started {
    match OnStartup::chosen(ctx) {
        OnStartup::NewTab => Started::Done,
        OnStartup::Layout => {
            let name = GeneralSettings::as_ref(ctx).startup_layout.to_string();
            let found =
                crate::user_config::load_launch_configs(&crate::user_config::launch_configs_dir())
                    .into_iter()
                    .find(|layout| layout.name == name);
            match found {
                Some(layout) => ctx.dispatch_global_action(
                    "root_view:open_launch_config",
                    &layouts::open_arg(layout),
                ),
                None => log::warn!("the layout to start with is not there: {name:?}"),
            }
            Started::Done
        }
        OnStartup::Continue if *GeneralSettings::as_ref(ctx).reopen_tabs => {
            reopen(ctx);
            Started::Done
        }
        OnStartup::Continue => Started::Restore,
    }
}

pub(crate) struct KeptTabs {
    started: Instant,
    /// Tabs were opened from the file at this start, and may still be on their way.
    reopened: bool,
    last: String,
}

impl Entity for KeptTabs {
    type Event = ();
}

impl SingletonEntity for KeptTabs {}

impl KeptTabs {
    pub(crate) fn new(ctx: &mut ModelContext<Self>) -> Self {
        Self::wait(ctx);
        Self {
            started: Instant::now(),
            reopened: false,
            last: String::new(),
        }
    }

    fn wait(ctx: &mut ModelContext<Self>) {
        ctx.spawn(async { Timer::after(KEEP_EVERY).await }, |me, _, ctx| {
            me.keep(ctx);
            Self::wait(ctx);
        });
    }

    /// Writes down what is open now. Not while the tabs of the last time are still opening,
    /// and never nothing: an app whose last window was closed starts with what was there.
    pub(crate) fn keep(&mut self, ctx: &AppContext) {
        look_at_sessions(ctx);
        if OnStartup::chosen(ctx) != OnStartup::Continue
            || !*GeneralSettings::as_ref(ctx).reopen_tabs
            || (self.reopened && self.started.elapsed() < SETTLED_AFTER)
        {
            return;
        }
        let windows = worth_keeping(windows(ctx));
        if windows.is_empty() {
            return;
        }
        let text = json!({ "windows": windows }).to_string();
        if text == self.last {
            return;
        }
        match file().map(|file| write(&file, &text)) {
            Some(Ok(())) => self.last = text,
            Some(Err(err)) => log::warn!("could not keep the open tabs: {err}"),
            None => {}
        }
    }
}

/// Opens the tabs of the last time, each window as it was. When there are none the app opens
/// its new tab.
fn reopen(ctx: &mut AppContext) {
    let Some(kept) = file()
        .and_then(|file| fs::read(file).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return;
    };
    let windows = kept["windows"].as_array().cloned().unwrap_or_default();
    let mut opened = false;
    for window in worth_keeping(windows) {
        let config = match layouts::launch_config_to_reopen(&with_ways_back(window)) {
            Ok(config) => config,
            Err(err) => {
                log::warn!("a kept window was not opened again: {err}");
                continue;
            }
        };
        ctx.dispatch_global_action("root_view:open_launch_config", &layouts::open_arg(config));
        opened = true;
    }
    if opened {
        KeptTabs::handle(ctx).update(ctx, |kept, _| kept.reopened = true);
    }
}

fn file() -> Option<PathBuf> {
    Some(warp_core::paths::data_dir().join(FILE))
}

/// Whole or not at all, and readable by this user only: commands stand in it.
fn write(file: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let half = file.with_extension("json.new");
    let _ = fs::remove_file(&half);
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&half)?;
    out.write_all(text.as_bytes())?;
    // Not `sync_all`: on a Mac that also has the disk empty its own cache, and the app's main
    // thread, which writes this, would wait for it. After a crash of the app or of the system the
    // file is whole all the same; only a power cut at this very moment may cost the newest one.
    // SAFETY: the file is open for as long as the call takes.
    if unsafe { libc::fsync(out.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    fs::rename(half, file)
}

fn windows(ctx: &AppContext) -> Vec<Value> {
    let mut ids: Vec<_> = ctx.window_ids().collect();
    ids.sort_by_key(ToString::to_string);
    ids.into_iter()
        .filter_map(|id| ctx.views_of_type::<Workspace>(id)?.into_iter().next())
        .map(|workspace| {
            let workspace = workspace.as_ref(ctx);
            let mut window = super::state::workspace_state(workspace, ctx);
            for_later(&mut window, workspace, ctx);
            window
        })
        .collect()
}

/// Notes for each tab that is in a session of tmux, screen and the like what leads back into it,
/// where the command that was typed there would make another one.
fn for_later(window: &mut Value, workspace: &Workspace, ctx: &AppContext) {
    let tabs = window["tabs"].as_array_mut().into_iter().flatten();
    for (tab, kept) in workspace.tabs.iter().zip(tabs) {
        let pane_group = tab.pane_group.as_ref(ctx);
        let panes = kept["panes"].as_array_mut().into_iter().flatten();
        for (pane_id, pane) in pane_group.visible_pane_ids().into_iter().zip(panes) {
            let Some(terminal) = pane_group.terminal_view_from_pane_id(pane_id, ctx) else {
                continue;
            };
            // The one it is in, or that it left: the tab says then how to go back.
            let command = pane["running_command"].as_str();
            let left = || {
                pane["left"]
                    .is_object()
                    .then(|| pane["last_command"].as_str())?
            };
            let Some(command) = command.or_else(left) else {
                continue;
            };
            if let Some(later) = memory::for_later(&terminal.id().to_string(), command) {
                pane["later"] = later;
            }
        }
    }
}

/// Which session such a tab is in is found by a look at what runs. A phone that is connected has
/// them made all the time; without one, one is made here now and then, off the app's thread, and
/// only where somebody has started such a program.
fn look_at_sessions(ctx: &AppContext) {
    const OFTEN_ENOUGH: Duration = Duration::from_secs(30);
    static LOOKS: AtomicBool = AtomicBool::new(false);
    if memory::age() < OFTEN_ENOUGH || LOOKS.load(Ordering::Acquire) {
        return;
    }
    if !memory::somebody_is_in() && !shown::somebody_runs_a_keeper(ctx) {
        return;
    }
    let panes = shown::panes(ctx);
    LOOKS.store(true, Ordering::Release);
    let look = std::thread::Builder::new().name("look-at-sessions".into());
    let begun = look.spawn(move || {
        let wanted = shown::Wanted {
            far: false,
            named: false,
        };
        shown::look(panes, wanted);
        LOOKS.store(false, Ordering::Release);
    });
    if begun.is_err() {
        LOOKS.store(false, Ordering::Release);
    }
}

/// The windows without those that hold one untouched tab, as the app opens by itself.
fn worth_keeping(windows: Vec<Value>) -> Vec<Value> {
    let many = windows.len() > 1;
    windows
        .into_iter()
        .filter(|window| {
            let tabs = window["tabs"].as_array().map_or(&[][..], Vec::as_slice);
            let untouched = |tab: &Value| {
                let panes = tab["panes"].as_array().map_or(&[][..], Vec::as_slice);
                tab["custom_title"].as_str().is_none_or(str::is_empty)
                    && panes.iter().all(|pane| {
                        pane["terminal"] == true
                            && pane["busy"] != true
                            && pane["last_command"].is_null()
                    })
            };
            !(tabs.is_empty() || many && tabs.len() == 1 && untouched(&tabs[0]))
        })
        .collect()
}

/// A tab at its prompt opens at its prompt. When its session went on elsewhere, or its last
/// line said how to come back, it says so again: nothing is started that did not run. A tab that
/// was in a session of tmux, screen and the like is in that very one again while it goes on.
fn with_ways_back(mut window: Value) -> Value {
    for tab in window["tabs"].as_array_mut().into_iter().flatten() {
        for pane in tab["panes"].as_array_mut().into_iter().flatten() {
            if pane["busy"] == true {
                if let (Some(command), later @ Value::Object(_)) =
                    (pane["running_command"].as_str(), &pane["later"])
                {
                    pane["running_command"] = json!(memory::after_a_start(command, later));
                }
                continue;
            }
            let there = memory::still_there(&pane["later"]);
            if let Some(command) = there.filter(|way| is_plain(way)).or_else(|| way_back(pane)) {
                pane["running_command"] = json!(format!("echo \"idle. resume with {command}\""));
            }
        }
    }
    window
}

/// The tabs of a window that only wait for a session which another tab of it shows: the id of
/// the one that waits, and of the one with the session. A tab that waits is at its prompt, and
/// nothing else is in it. It has left the very session that the other is in or, where that is not
/// known, says how to go back (`way_back`), and the other runs that command.
pub(super) fn twins(window: &Value) -> Vec<(String, String)> {
    let tabs = window["tabs"].as_array().map_or(&[][..], Vec::as_slice);
    let only = |tab: &Value| -> Option<Value> {
        let panes = tab["panes"].as_array()?;
        (panes.len() == 1).then(|| panes[0].clone())
    };
    let id = |tab: &Value| tab["id"].as_str().map(str::to_owned);
    let running: Vec<(String, String)> = tabs
        .iter()
        .filter_map(|tab| {
            let pane = only(tab)
                .filter(|pane| pane["busy"] == true && pane["running_command_secret"] != true)?;
            Some((
                pane["running_command"].as_str()?.trim().to_owned(),
                id(tab)?,
            ))
        })
        .collect();
    let which = |session: &Value| Some((session["by"].as_str()?.to_owned(), session["id"].clone()));
    let shown: Vec<((String, Value), String)> = tabs
        .iter()
        .filter_map(|tab| {
            let pane = only(tab).filter(|pane| pane["busy"] == true)?;
            Some((which(&pane["kept"])?, id(tab)?))
        })
        .collect();
    tabs.iter()
        .filter_map(|tab| {
            let pane = only(tab).filter(|pane| pane["busy"] != true)?;
            // One that only has the session's name may have had something else to do since.
            let line = pane["last_line"].as_str().unwrap_or_default();
            if let (Some(left), true) = (which(&pane["left"]), layouts::left_session(line)) {
                let (_, live) = shown.iter().find(|(session, _)| *session == left)?;
                return Some((id(tab)?, live.clone()));
            }
            let command = way_back(&pane)?;
            let (_, live) = running.iter().find(|(runs, _)| *runs == command)?;
            Some((id(tab)?, live.clone()))
        })
        .collect()
}

fn way_back(pane: &Value) -> Option<String> {
    const HINT: &str = "resume with ";
    let line = pane["last_line"].as_str()?.trim();
    let command = if layouts::left_session(line) {
        pane["last_command"].as_str()?
    } else {
        let at = line.to_ascii_lowercase().find(HINT)?;
        line.get(at + HINT.len()..)?.trim_end_matches('.')
    }
    .trim();
    // One that makes another session each time is no way back.
    (is_plain(command) && !keeper::leads_elsewhere(command)).then(|| command.to_owned())
}

/// It is put between double quotes for a shell: only what means nothing there.
fn is_plain(command: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || " ._-/:@=+,".contains(c);
    !command.is_empty() && command.len() <= 200 && command.chars().all(plain)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(more: Value) -> Value {
        let mut pane = json!({"terminal": true, "focused": true, "busy": false, "cwd": "/"});
        for (key, value) in more.as_object().unwrap() {
            pane[key] = value.clone();
        }
        pane
    }

    fn tab(title: Option<&str>, more: Value) -> Value {
        json!({"custom_title": title, "panes": [pane(more)]})
    }

    fn commands(window: Value) -> Vec<Option<String>> {
        let config = layouts::launch_config_to_reopen(&with_ways_back(window)).unwrap();
        let yaml = serde_json::to_value(&config.windows[0]).unwrap();
        yaml["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| {
                tab["layout"]["commands"][0]["exec"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect()
    }

    #[test]
    fn a_session_runs_again_and_the_rest_waits_as_it_was() {
        let window = json!({"groups": [], "tabs": [
            tab(Some("FERN"), json!({"busy": true, "running_command": "wk FERN"})),
            // Moved to the other Mac: not taken back.
            tab(Some("MAPLE"), json!({"last_command": "wk MAPLE", "last_line": "[detached (from session MAPLE)]"})),
            tab(Some("PINE"), json!({"last_command": "echo \"idle. resume with wk PINE\"", "last_line": "idle. resume with wk PINE"})),
            tab(None, json!({"last_command": "rm -rf build", "last_line": "done"})),
            tab(None, json!({"last_command": "x", "last_line": "resume with $(rm -rf ~)"})),
            tab(None, json!({"busy": true, "running_command": "psql ****", "running_command_secret": true})),
            // Typed in several lines: it is not run again, and keeps no other tab from being opened.
            tab(None, json!({"busy": true, "running_command": "while true\ndo sleep 5\ndone"})),
            tab(Some("ASH"), json!({"busy": true, "running_command": "wk ASH"})),
        ]});
        let text = |text: &str| Some(text.to_owned());
        assert_eq!(
            commands(window),
            [
                text("wk FERN"),
                text("echo \"idle. resume with wk MAPLE\""),
                text("echo \"idle. resume with wk PINE\""),
                None,
                None,
                None,
                None,
                text("wk ASH")
            ]
        );
    }

    /// The session that a tab was in, while its server runs; else what was typed, alone. Both, one
    /// for when the other fails, would bring several tabs into one session after a restart of the
    /// computer, as tmux counts them from 0 again.
    #[test]
    fn a_tab_is_in_its_very_session_again() {
        let me = std::process::id();
        let started = super::super::sessions::started(me).unwrap();
        let later = |server: Value, since: Value| {
            let later = json!({"back": "screen -x 22.api", "server": server, "since": since});
            tab(
                None,
                json!({"busy": true, "running_command": "screen -S api", "later": later}),
            )
        };
        let window = json!({"groups": [], "tabs": [
            later(json!(me), json!(started)),
            // Another process has its number now, or none.
            later(json!(me), json!(started + 5000)),
            later(json!(4_000_000), json!(started)),
            tab(None, json!({"busy": true, "running_command": "wk FERN"})),
        ]});
        let found: Vec<String> = commands(window).into_iter().flatten().collect();
        assert_eq!(
            found,
            [
                "screen -x 22.api",
                "screen -S api",
                "screen -S api",
                "wk FERN"
            ]
        );
    }

    /// It says how to go into the very session that it left, and nothing that would make another.
    #[test]
    fn a_tab_that_left_a_session_says_the_way_back() {
        let me = std::process::id();
        let started = super::super::sessions::started(me).unwrap();
        let left = |server: u32| {
            let later = json!({"back": "screen -x 22.api", "server": server, "since": started});
            let line = "[detached from 22.api]";
            tab(
                None,
                json!({"last_command": "screen -S api", "last_line": line, "later": later}),
            )
        };
        let window = json!({"groups": [], "tabs": [left(me), left(4_000_000)]});
        let way = "echo \"idle. resume with screen -x 22.api\"".to_owned();
        assert_eq!(commands(window), [Some(way), None]);
    }

    #[test]
    fn what_the_app_starts_with() {
        // Chosen counts; before that, what the older switches said.
        assert_eq!(OnStartup::of("layout", true), OnStartup::Layout);
        assert_eq!(OnStartup::of("new_tab", true), OnStartup::NewTab);
        assert_eq!(OnStartup::of("", true), OnStartup::Continue);
        assert_eq!(OnStartup::of("", false), OnStartup::NewTab);
        assert_eq!(OnStartup::of("something", false), OnStartup::NewTab);
        assert!(OnStartup::Continue.restores(false) && !OnStartup::Continue.restores(true));
        assert!(!OnStartup::NewTab.restores(false) && !OnStartup::Layout.restores(false));
    }

    #[test]
    fn a_tab_that_waits_for_a_session_open_in_another() {
        let named = |id: &str, more: Value| json!({"id": id, "panes": [pane(more)]});
        let window = json!({"tabs": [
            named("1", json!({"last_command": "echo", "last_line": "idle. resume with wk MAPLE"})),
            named("2", json!({"last_command": "wk REED", "last_line": "[detached (from session REED)]"})),
            named("3", json!({"last_command": "echo", "last_line": "idle. resume with wk PINE"})),
            named("4", json!({"last_command": "ls", "last_line": "a.txt"})),
            named("5", json!({"busy": true, "running_command": "wk MAPLE"})),
            named("6", json!({"busy": true, "running_command": "wk REED"})),
            named("7", json!({"last_command": "echo", "last_line": "idle. resume with wk MAPLE"})),
            {"id": "8", "panes": [
                pane(json!({"last_command": "echo", "last_line": "idle. resume with wk MAPLE"})),
                pane(json!({}))]},
        ]});
        let pairs = twins(&window);
        let pairs: Vec<(&str, &str)> = pairs.iter().map(|(a, b)| (&**a, &**b)).collect();
        // PINE is open nowhere; what has a second pane is more than a tab that waits.
        assert_eq!(pairs, [("1", "5"), ("2", "6"), ("7", "5")]);
    }

    /// The sessions are told apart, whatever was typed to be in them.
    #[test]
    fn a_tab_gives_way_only_to_one_that_shows_its_session() {
        let session = |id: &str| json!({"by": "tmux", "name": id, "id": format!("30/{id}")});
        let named = |id: &str, more: Value| json!({"id": id, "panes": [pane(more)]});
        let left = |id: &str, session: Value| {
            let line = "[detached (from session 0)]";
            named(
                id,
                json!({"last_command": "tmux", "last_line": line, "left": session}),
            )
        };
        let shows = |id: &str, command: &str, session: Value| {
            named(
                id,
                json!({"busy": true, "running_command": command, "kept": session}),
            )
        };
        let window = json!({"tabs": [
            left("1", session("0")),
            shows("2", "tmux", session("1")),
            left("3", session("2")),
            shows("4", "tmux attach -t 2", session("2")),
        ]});
        assert_eq!(twins(&window), [("3".to_owned(), "4".to_owned())]);

        // It has the name of that session, and something else ran in it.
        let other = named(
            "5",
            json!({"last_command": "make", "last_line": "done", "left": session("2")}),
        );
        let window = json!({"tabs": [other, shows("4", "tmux attach -t 2", session("2"))]});
        assert!(twins(&window).is_empty());
    }

    #[test]
    fn more_tabs_than_a_phone_may_send() {
        let tabs: Vec<Value> = (0..450)
            .map(|at| tab(Some(&format!("T{at}")), json!({})))
            .collect();
        assert_eq!(commands(json!({"groups": [], "tabs": tabs})).len(), 450);
    }

    #[test]
    fn the_empty_window_next_to_others_is_not_kept() {
        let empty = json!({"groups": [], "tabs": [tab(None, json!({}))]});
        let used = json!({"groups": [], "tabs": [tab(Some("A"), json!({}))]});
        let kept = |windows: &[&Value]| {
            worth_keeping(windows.iter().map(|window| (*window).clone()).collect()).len()
        };
        assert_eq!(kept(&[&empty, &used]), 1);
        assert_eq!(kept(&[&empty]), 1);
        assert_eq!(kept(&[&used, &used]), 2);
        assert_eq!(kept(&[&json!({"tabs": []})]), 0);
    }

    #[test]
    fn written_for_this_user_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("new").join(FILE);
        write(&file, "one").unwrap();
        write(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(fs::read_dir(file.parent().unwrap()).unwrap().count(), 1);
    }
}
