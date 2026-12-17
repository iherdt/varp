//! The add-on (`addon`) in the app's own windows: a notice that offers it
//! once, and the switch in Settings > Third party CLI agents.

use std::time::Duration;

use warp_core::user_preferences::GetUserPreferences as _;
use warpui::r#async::Timer;
use warpui::windowing::WindowManager;
use warpui::{AppContext, ModelContext, SingletonEntity as _, WindowId};

use super::super::{RemoteBridgeServer, sessions};
use super::addon::{Addon, Problem};
use crate::root_view::has_completed_local_onboarding;
use crate::view_components::{DismissibleToast, ToastLink};
use crate::workspace::{ToastStack, WorkspaceAction};

/// What the switch does, for the notice and for Settings.
pub(crate) const EXPLANATION: &str = "Claude Code tells how full its context is to its status line \
     command only. Varp can set itself as that command in Claude Code's settings.json and then run \
     yours, so your status line stays as it is. Your phone then shows the context too.";

/// Set once the notice was shown, or the add-on was there without it.
const OFFERED_KEY: &str = "AgentReportsOffered";

/// The notice waits this long after the start, and between two looks.
const WAIT: Duration = Duration::from_secs(20);

const NOTICE: &str = "agent_reports_offer";

fn addon() -> Option<Addon> {
    let home = dirs::home_dir()?;
    let folders = sessions::folders(&home);
    Some(Addon::new(&home, folders))
}

/// Whether the add-on is on; none when Claude Code is not used on this Mac.
pub(crate) fn state() -> Option<bool> {
    addon()
        .filter(Addon::possible)
        .map(|addon| addon.installed())
}

pub(in super::super) fn start(ctx: &mut ModelContext<RemoteBridgeServer>) {
    if cfg!(any(test, feature = "integration_tests")) {
        return;
    }
    if let Some(addon) = addon() {
        addon.refresh();
    }
    if !was_offered(ctx) {
        offer_later(ctx);
    }
}

fn was_offered(ctx: &AppContext) -> bool {
    ctx.private_user_preferences()
        .read_value(OFFERED_KEY)
        .is_ok_and(|value| value.is_some())
}

/// Offers it when somebody is there to answer: a window of the app is in
/// front, and the first start's own pages are done.
fn offer_later(ctx: &mut ModelContext<RemoteBridgeServer>) {
    ctx.spawn(Timer::after(WAIT), |_, _, ctx| {
        let window = WindowManager::as_ref(ctx).active_window();
        let (Some(window), Some(on), true) = (window, state(), has_completed_local_onboarding(ctx))
        else {
            offer_later(ctx);
            return;
        };
        if let Err(err) = ctx
            .private_user_preferences()
            .write_value(OFFERED_KEY, "true".to_owned())
        {
            log::warn!("the offer of the status line helper was not noted: {err}");
        }
        if on {
            return;
        }
        let notice =
            DismissibleToast::default(format!("See how full Claude's context is. {EXPLANATION}"))
                .with_object_id(NOTICE.to_owned())
                .with_link(
                    ToastLink::new("Turn on".to_owned())
                        .with_onclick_action(WorkspaceAction::TurnOnAgentReports),
                );
        ToastStack::handle(ctx).update(ctx, |toasts, ctx| {
            toasts.add_persistent_toast(notice, window, ctx);
        });
    });
}

/// Turns it on or off, only ever after a click of the person.
pub(crate) fn set(on: bool, window: WindowId, ctx: &mut AppContext) {
    let done = addon()
        .ok_or_else(|| Problem("no home folder".to_owned()))
        .and_then(|addon| if on { addon.install() } else { addon.remove() });
    ToastStack::handle(ctx).update(ctx, |toasts, ctx| {
        toasts.remove_toast_by_identifier(NOTICE.to_owned(), window, ctx);
        let said = match done {
            Ok(()) if on => DismissibleToast::success(
                "Claude Code now reports its context. Settings > Third party CLI agents turns it off."
                    .to_owned(),
            ),
            Ok(()) => return,
            Err(problem) => DismissibleToast::error(format!(
                "Claude Code's settings were not changed: {}",
                problem.0
            )),
        };
        toasts.add_ephemeral_toast(said, window, ctx);
    });
}
