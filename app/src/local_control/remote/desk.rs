//! Fork (Varp): what Varp does for the computer it runs on, besides its windows (macOS).
//!
//! It keeps the computer from going to sleep by itself where that is wanted
//! (`general.keep_awake`): while an agent in a tab works, or as long as Varp is open. Asleep,
//! the agents stop and no phone reaches the computer. The screen may still turn off, and on
//! battery power the computer sleeps as always unless `general.keep_awake_on_battery` says
//! otherwise. (A laptop whose lid is closed sleeps whatever an app asks for.)
//!
//! And it shows an item in the menu bar (`general.show_in_menu_bar`): how many agents work
//! and how many wait for an answer, and a menu with their tabs, a new tab, the settings and
//! Quit.
//!
//! Both go by the agents in the tabs of this computer. A session that a tab shows from
//! another machine is not asked about here: that would take a connection every time.

use std::sync::LazyLock;

use tokio::sync::Notify;

use super::BridgeSpawner;
use crate::settings::KeepAwake;

static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// One of the settings was changed: it holds at once.
pub(crate) fn changed() {
    WAKE.notify_one();
}

#[cfg(not(target_os = "macos"))]
pub(super) fn start(_: &tokio::runtime::Handle, _: BridgeSpawner) {}

#[cfg(target_os = "macos")]
pub(super) fn start(runtime: &tokio::runtime::Handle, spawner: BridgeSpawner) {
    runtime.spawn(mac::run(spawner));
}

/// An agent that works or waits, and the tab it is in.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Agent {
    tab: String,
    name: String,
    /// It asks something, and goes on only with an answer.
    waits: bool,
    /// Agents of its own that work for it.
    helpers: u32,
}

impl Agent {
    /// Its line in the menu: its name, and how many threads (agents of its own) work for it.
    fn line(&self) -> String {
        match self.helpers {
            0 => self.name.clone(),
            1 => format!("{} \u{00B7} 1 thread", self.name),
            more => format!("{} \u{00B7} {more} threads", self.name),
        }
    }
}

/// What a look found in a pane: its tab, the session's name, its folder, and Claude Code's word
/// for what it does.
struct Seen<'a> {
    tab: &'a str,
    session: &'a str,
    folder: &'a str,
    status: &'a str,
    helpers: u32,
}

/// The agents that work or wait, one for each tab, those that wait first. `named`: the tabs
/// with a name of their own (id and name), which is what the person knows them by.
fn listed<'a>(seen: impl Iterator<Item = Seen<'a>>, named: &[(String, String)]) -> Vec<Agent> {
    let mut all: Vec<Agent> = Vec::new();
    for one in seen {
        let waits = match one.status {
            "waiting" => true,
            "busy" => false,
            // At its prompt while agents of its own are still at it: its work goes on.
            _ if one.helpers > 0 => false,
            _ => continue,
        };
        if let Some(known) = all.iter_mut().find(|agent| agent.tab == one.tab) {
            known.waits |= waits;
            known.helpers += one.helpers;
            continue;
        }
        let given = named.iter().find(|(tab, _)| tab == one.tab);
        let folder = one.folder.trim_end_matches('/').rsplit('/').next();
        let name = given
            .map(|(_, name)| name.as_str())
            .or(Some(one.session).filter(|name| !name.is_empty()))
            .or(folder.filter(|name| !name.is_empty()))
            .unwrap_or("Agent");
        all.push(Agent {
            tab: one.tab.to_owned(),
            name: name.to_owned(),
            waits,
            helpers: one.helpers,
        });
    }
    all.sort_by(|a, b| (!a.waits, a.name.to_lowercase()).cmp(&(!b.waits, b.name.to_lowercase())));
    all
}

/// Beside the mark in the menu bar: how many work, and with a dot how many wait. Nothing
/// while none does either.
fn title(agents: &[Agent]) -> String {
    let waiting = agents.iter().filter(|agent| agent.waits).count();
    let working = agents.len() - waiting;
    let mut parts = Vec::new();
    if working > 0 {
        parts.push(working.to_string());
    }
    if waiting > 0 {
        parts.push(format!("\u{2022}{waiting}"));
    }
    parts.join(" ")
}

fn in_words(agents: &[Agent]) -> String {
    let waiting = agents.iter().filter(|agent| agent.waits).count();
    let working = agents.len() - waiting;
    let count = |n: usize, one: &str, more: &str| match n {
        1 => format!("1 {one}"),
        n => format!("{n} {more}"),
    };
    match (working, waiting) {
        (0, 0) => "Varp: no agent is working".to_owned(),
        (working, 0) => format!("Varp: {}", count(working, "agent works", "agents work")),
        (0, waiting) => format!(
            "Varp: {}",
            count(waiting, "agent waits for you", "agents wait for you")
        ),
        (working, waiting) => format!(
            "Varp: {}, {}",
            count(working, "agent works", "agents work"),
            count(waiting, "waits for you", "wait for you")
        ),
    }
}

/// Whether the computer is kept awake now. `works`: whether an agent does, `None` when that
/// could not be told; then it stays as it `was`.
fn keeps_awake(
    wish: KeepAwake,
    works: Option<bool>,
    was: bool,
    on_battery: bool,
    also_on_battery: bool,
) -> bool {
    let wanted = match wish {
        KeepAwake::Never => false,
        KeepAwake::Open => true,
        KeepAwake::Agents => works.unwrap_or(was),
    };
    wanted && (also_on_battery || !on_battery)
}

#[cfg(target_os = "macos")]
mod mac {
    use std::time::Duration;

    use serde_json::json;
    use warpui::actions::StandardAction;
    use warpui::platform::mac::{StatusItem, set_status_item};
    use warpui::platform::menu::{
        CustomMenuItem, Menu, MenuItem, MenuItemProperties, MenuItemPropertyChanges,
    };
    use warpui::{AppContext, SingletonEntity as _};

    use super::super::{BridgeSpawner, ops, shown};
    use super::{Agent, Seen, WAKE, in_words, keeps_awake, listed, title};
    use crate::local_control::LocalControlBridge;
    use crate::settings::{KeepAwake, VarpDeskSettings};

    /// How often it looks. A change of the settings does not wait for it (`changed`).
    const EVERY: Duration = Duration::from_secs(20);
    /// Varp's mark, black and clear (script/personal/menu-bar-mark.swift draws it).
    const MARK: &[u8] = include_bytes!("menu-bar-mark.png");

    pub(super) async fn run(spawner: BridgeSpawner) {
        let mut awake: Option<power::Awake> = None;
        let mut shown: Option<Vec<Agent>> = None;
        loop {
            let asked = spawner
                .spawn(|_, ctx| {
                    let settings = VarpDeskSettings::as_ref(ctx);
                    let wish = (
                        *settings.keep_awake,
                        *settings.keep_awake_on_battery,
                        *settings.show_in_menu_bar,
                    );
                    let looks = wish.2 || wish.0 == KeepAwake::Agents;
                    (
                        wish,
                        looks.then(|| (shown::panes(ctx), shown::named_tabs(ctx))),
                    )
                })
                .await;
            let Ok(((wish, also_on_battery, bar), looked)) = asked else {
                return;
            };
            let agents = match looked {
                Some((panes, named)) => {
                    let found = tokio::task::spawn_blocking(move || agents(panes, &named)).await;
                    found.ok().flatten()
                }
                None => Some(Vec::new()),
            };
            let works = agents
                .as_ref()
                .map(|all| all.iter().any(|agent| !agent.waits));
            let keeps = keeps_awake(
                wish,
                works,
                awake.is_some(),
                power::on_battery(),
                also_on_battery,
            );
            if keeps != awake.is_some() {
                awake = keeps.then(power::Awake::new).flatten();
            }
            // What could not be told stays as it stands there.
            let now = bar.then(|| agents.or_else(|| shown.clone()).unwrap_or_default());
            if now != shown {
                let show = now.clone();
                if spawner.spawn(move |_, _| show_in_bar(show)).await.is_err() {
                    return;
                }
                shown = now;
            }
            let _ = tokio::time::timeout(EVERY, WAKE.notified()).await;
        }
    }

    /// Not for the app's own thread: it looks at the running processes.
    fn agents(panes: shown::Panes, named: &[(String, String)]) -> Option<Vec<Agent>> {
        let wanted = shown::Wanted {
            far: false,
            named: false,
        };
        let found = shown::look(panes, wanted)?;
        let seen = found.places.iter().map(|place| Seen {
            tab: place.tab(),
            session: &place.name,
            folder: &place.cwd,
            status: &place.status,
            helpers: place.helpers.unwrap_or(0),
        });
        Some(listed(seen, named))
    }

    fn no_updates(_: &MenuItemProperties, _: &mut AppContext) -> MenuItemPropertyChanges {
        MenuItemPropertyChanges::default()
    }

    /// A line that only says something.
    fn heading(words: &str) -> MenuItem {
        let mut item = CustomMenuItem::new(words, |_| {}, no_updates, None);
        item.properties.disabled = true;
        MenuItem::Custom(item)
    }

    /// What Varp's own bridge does for a phone, done for the menu: `control` with these words.
    fn control(args: serde_json::Value, ctx: &mut AppContext) {
        LocalControlBridge::handle(ctx).update(ctx, |bridge, ctx| {
            if ops::control(bridge, &args, ctx).is_err() {
                log::info!("menu bar: {} was not done", args["action"]);
            }
        });
        ctx.windows().activate_app();
    }

    fn menu(agents: &[Agent]) -> Menu {
        let mut items = Vec::new();
        for (waits, words) in [(true, "Waiting for You"), (false, "Working")] {
            let mut of_it = agents
                .iter()
                .filter(|agent| agent.waits == waits)
                .peekable();
            if of_it.peek().is_some() {
                items.push(heading(words));
            }
            for agent in of_it {
                let tab = agent.tab.clone();
                let go = move |ctx: &mut AppContext| {
                    let target = json!({ "tab": { "type": "id", "id": tab } });
                    control(json!({ "action": "tab.activate", "target": target }), ctx);
                };
                items.push(MenuItem::Custom(CustomMenuItem::new(
                    &agent.line(),
                    go,
                    no_updates,
                    None,
                )));
            }
        }
        if agents.is_empty() {
            items.push(heading("No Agent Is Working"));
        }
        items.push(MenuItem::Separator);
        let new_tab = |ctx: &mut AppContext| control(json!({ "action": "tab.create" }), ctx);
        items.push(MenuItem::Custom(CustomMenuItem::new(
            "New Tab", new_tab, no_updates, None,
        )));
        let settings = |ctx: &mut AppContext| {
            ctx.windows().activate_app();
            crate::app_menus::show_settings(ctx);
        };
        items.push(MenuItem::Custom(CustomMenuItem::new(
            "Settings\u{2026}",
            settings,
            no_updates,
            None,
        )));
        items.push(MenuItem::Separator);
        items.push(MenuItem::Standard(StandardAction::Quit));
        Menu::new("Varp", items)
    }

    /// On the app's own thread.
    fn show_in_bar(agents: Option<Vec<Agent>>) {
        set_status_item(agents.map(|agents| StatusItem {
            image: MARK,
            size: (22., 17.),
            title: title(&agents),
            tooltip: in_words(&agents),
            menu: menu(&agents),
        }));
    }

    /// The computer's power: what it runs on, and its promise not to sleep.
    mod power {
        use std::ffi::c_void;

        use core_foundation::base::TCFType;
        use core_foundation::string::{CFString, CFStringRef};

        #[link(name = "IOKit", kind = "framework")]
        unsafe extern "C" {
            fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> CFStringRef;
            fn IOPMAssertionCreateWithName(
                kind: CFStringRef,
                level: u32,
                name: CFStringRef,
                id: *mut u32,
            ) -> i32;
            fn IOPMAssertionRelease(id: u32) -> i32;
        }

        pub(super) fn on_battery() -> bool {
            let source = unsafe { IOPSGetProvidingPowerSourceType(std::ptr::null()) };
            // (Not ours to release: "Get".)
            !source.is_null()
                && unsafe { CFString::wrap_under_get_rule(source) }.to_string() == "Battery Power"
        }

        /// While this is held the computer does not go to sleep by itself. Its screen may. It shows
        /// in `pmset -g assertions` under Varp's name.
        pub(super) struct Awake(u32);

        impl Awake {
            pub(super) fn new() -> Option<Self> {
                let kind = CFString::from_static_string("PreventUserIdleSystemSleep");
                let name = CFString::from_static_string("Varp keeps the computer awake");
                let mut id = 0;
                // (255: on.)
                let made = unsafe {
                    IOPMAssertionCreateWithName(
                        kind.as_concrete_TypeRef(),
                        255,
                        name.as_concrete_TypeRef(),
                        &mut id,
                    )
                };
                log::info!(
                    "keeping the computer awake: {}",
                    if made == 0 { "on" } else { "refused" }
                );
                (made == 0).then_some(Self(id))
            }
        }

        impl Drop for Awake {
            fn drop(&mut self) {
                unsafe { IOPMAssertionRelease(self.0) };
                log::info!("keeping the computer awake: off");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen<'a>(tab: &'a str, session: &'a str, folder: &'a str, status: &'a str) -> Seen<'a> {
        Seen {
            tab,
            session,
            folder,
            status,
            helpers: 0,
        }
    }

    #[test]
    fn the_agents_that_work_or_wait() {
        let named = [("2".to_owned(), "FERN".to_owned())];
        let all = listed(
            [
                seen("1", "pine", "/Users/me/pine", "busy"),
                seen("2", "s2", "/Users/me", "waiting"),
                seen("3", "ash", "/", "idle"),
                seen("4", "", "/Users/me/maple/", "busy"),
                seen("5", "", "", ""),
                // A second pane of a tab: the tab is there once, and waits if one of them does.
                seen("1", "pine-2", "/", "waiting"),
            ]
            .into_iter(),
            &named,
        );
        let said: Vec<(&str, &str, bool)> = all
            .iter()
            .map(|agent| (agent.tab.as_str(), agent.name.as_str(), agent.waits))
            .collect();
        assert_eq!(
            said,
            [
                ("2", "FERN", true),
                ("1", "pine", true),
                ("4", "maple", false)
            ]
        );
        assert_eq!(title(&all), "1 \u{2022}2");
        assert_eq!(in_words(&all), "Varp: 1 agent works, 2 wait for you");
        assert_eq!(title(&all[2..]), "1");
        assert_eq!(title(&all[..1]), "\u{2022}1");
        assert_eq!(in_words(&all[..1]), "Varp: 1 agent waits for you");
        assert_eq!(
            (title(&[]), in_words(&[])),
            (String::new(), "Varp: no agent is working".to_owned())
        );
    }

    #[test]
    fn an_agent_whose_own_agents_work_is_at_work() {
        let with = |tab: &'static str, status: &'static str, helpers| Seen {
            helpers,
            ..seen(tab, tab, "/", status)
        };
        let all = listed(
            [
                with("FERN", "busy", 3),
                // At its prompt, and its agents go on: it counts as working.
                with("PINE", "idle", 1),
                with("ASH", "idle", 0),
                with("MAPLE", "waiting", 0),
            ]
            .into_iter(),
            &[],
        );
        let lines: Vec<String> = all.iter().map(Agent::line).collect();
        assert_eq!(
            lines,
            ["MAPLE", "FERN \u{00B7} 3 threads", "PINE \u{00B7} 1 thread"]
        );
        assert_eq!(title(&all), "2 \u{2022}1");
    }

    #[test]
    fn when_the_computer_is_kept_awake() {
        use KeepAwake::*;
        assert!(!keeps_awake(Never, Some(true), true, false, true));
        assert!(keeps_awake(Open, Some(false), false, false, false));
        assert!(keeps_awake(Agents, Some(true), false, false, false));
        assert!(!keeps_awake(Agents, Some(false), true, false, false));
        // Not known: as it was.
        assert!(keeps_awake(Agents, None, true, false, false));
        assert!(!keeps_awake(Agents, None, false, false, false));
        // On battery only when that is wanted.
        assert!(!keeps_awake(Open, None, true, true, false));
        assert!(keeps_awake(Open, None, false, true, true));
    }
}
