//! What lets an agent report itself, in the app's own windows: a notice that
//! offers it once for each agent, and the switches in Settings > Third party
//! CLI agents. For Claude Code that is the helper for its status line
//! (`addon`), for OpenCode a plugin (`opencode`).

use std::time::Duration;

use warp_core::user_preferences::GetUserPreferences as _;
use warpui::r#async::Timer;
use warpui::windowing::WindowManager;
use warpui::{AppContext, ModelContext, SingletonEntity as _, WindowId};

use super::super::{RemoteBridgeServer, sessions};
use super::addon::{Addon, Problem};
use super::opencode::Plugin;
use crate::root_view::has_completed_local_onboarding;
use crate::view_components::{DismissibleToast, ToastLink};
use crate::workspace::{ReportingAgent, ToastStack, WorkspaceAction};

/// The notice waits this long after the start, and between two looks.
const WAIT: Duration = Duration::from_secs(20);

const NOTICE: &str = "agent_reports_offer";

const ALL: [ReportingAgent; 2] = [ReportingAgent::Claude, ReportingAgent::OpenCode];

/// What the switch does, for the notice and for Settings.
pub(crate) fn explanation(agent: ReportingAgent) -> &'static str {
    match agent {
        ReportingAgent::Claude => {
            "Claude Code tells how full its context is to its status line \
             command only. Varp can set itself as that command in Claude Code's settings.json and \
             then run yours, so your status line stays as it is. Your phone then shows the context \
             too."
        }
        ReportingAgent::OpenCode => {
            "Varp can add a small plugin to OpenCode, in \
             ~/.config/opencode/plugins/varp. Your phone then shows OpenCode as a conversation, \
             and you can answer it there. Your OpenCode settings stay as they are."
        }
    }
}

/// Set once the notice was shown, or it was on without it.
fn offered_key(agent: ReportingAgent) -> &'static str {
    match agent {
        ReportingAgent::Claude => "AgentReportsOffered",
        ReportingAgent::OpenCode => "OpenCodeReportsOffered",
    }
}

fn addon() -> Option<Addon> {
    let home = dirs::home_dir()?;
    let folders = sessions::folders(&home);
    Some(Addon::new(&home, folders))
}

fn plugin() -> Option<Plugin> {
    dirs::home_dir().map(|home| Plugin::new(&home))
}

/// Whether it is on; none when the agent is not used on this Mac.
pub(crate) fn state(agent: ReportingAgent) -> Option<bool> {
    match agent {
        ReportingAgent::Claude => addon()
            .filter(Addon::possible)
            .map(|addon| addon.installed()),
        ReportingAgent::OpenCode => plugin()
            .filter(Plugin::possible)
            .map(|plugin| plugin.installed()),
    }
}

pub(in super::super) fn start(ctx: &mut ModelContext<RemoteBridgeServer>) {
    if cfg!(any(test, feature = "integration_tests")) {
        return;
    }
    if let Some(home) = dirs::home_dir() {
        super::live::welcome(&home);
    }
    if let Some(addon) = addon() {
        addon.refresh();
    }
    if let Some(plugin) = plugin() {
        plugin.refresh();
    }
    offer_later(ctx);
}

fn was_offered(agent: ReportingAgent, ctx: &AppContext) -> bool {
    ctx.private_user_preferences()
        .read_value(offered_key(agent))
        .is_ok_and(|value| value.is_some())
}

/// Offers it when somebody is there to answer: a window of the app is in
/// front, and the first start's own pages are done. One notice for each
/// start of the app.
fn offer_later(ctx: &mut ModelContext<RemoteBridgeServer>) {
    let open: Vec<_> = ALL
        .into_iter()
        .filter(|agent| !was_offered(*agent, ctx))
        .collect();
    if open.is_empty() {
        return;
    }
    ctx.spawn(Timer::after(WAIT), move |_, _, ctx| {
        let window = WindowManager::as_ref(ctx).active_window();
        let (Some(window), true) = (window, has_completed_local_onboarding(ctx)) else {
            offer_later(ctx);
            return;
        };
        for agent in open {
            let Some(on) = state(agent) else {
                continue;
            };
            if let Err(err) = ctx
                .private_user_preferences()
                .write_value(offered_key(agent), "true".to_owned())
            {
                log::warn!("the offer to let an agent report was not noted: {err}");
            }
            if !on {
                offer(agent, window, ctx);
                return;
            }
        }
        offer_later(ctx);
    });
}

fn offer(agent: ReportingAgent, window: WindowId, ctx: &mut AppContext) {
    let title = match agent {
        ReportingAgent::Claude => "See how full Claude's context is.",
        ReportingAgent::OpenCode => "Use OpenCode from your phone.",
    };
    let notice = DismissibleToast::default(format!("{title} {}", explanation(agent)))
        .with_object_id(NOTICE.to_owned())
        .with_link(
            ToastLink::new("Turn on".to_owned())
                .with_onclick_action(WorkspaceAction::TurnOnAgentReports(agent)),
        );
    ToastStack::handle(ctx).update(ctx, |toasts, ctx| {
        toasts.add_persistent_toast(notice, window, ctx);
    });
}

/// Turns it on or off, only ever after a click of the person.
pub(crate) fn set(agent: ReportingAgent, on: bool, window: WindowId, ctx: &mut AppContext) {
    let no_home = || Problem("no home folder".to_owned());
    let done = match agent {
        ReportingAgent::Claude => addon()
            .ok_or_else(no_home)
            .and_then(|addon| if on { addon.install() } else { addon.remove() }),
        ReportingAgent::OpenCode => plugin().ok_or_else(no_home).and_then(|plugin| {
            if on {
                plugin.install()
            } else {
                plugin.remove()
            }
        }),
    };
    let (turned_on, failed) = match agent {
        ReportingAgent::Claude => (
            "Claude Code now reports its context.",
            "Claude Code's settings were not changed",
        ),
        ReportingAgent::OpenCode => (
            "OpenCode reports to Varp from its next start.",
            "The plugin for OpenCode was not changed",
        ),
    };
    ToastStack::handle(ctx).update(ctx, |toasts, ctx| {
        toasts.remove_toast_by_identifier(NOTICE.to_owned(), window, ctx);
        let said = match done {
            Ok(()) if on => DismissibleToast::success(format!(
                "{turned_on} Settings > Third party CLI agents turns it off."
            )),
            Ok(()) => return,
            Err(problem) => DismissibleToast::error(format!("{failed}: {}", problem.0)),
        };
        toasts.add_ephemeral_toast(said, window, ctx);
    });
}
