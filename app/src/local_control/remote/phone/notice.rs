//! What the person at the Mac is told about pairing, wherever they are: a phone that
//! waits for the answer, and one that was let in, are said in a notification of the
//! system. Nothing is opened on its own: pairing is open only while the person has
//! Settings > Remote Control in front of them.

use std::sync::OnceLock;

use warpui::notification::UserNotification;
use warpui::{ModelContext, TypedActionView as _};

use super::super::BridgeSpawner;
use crate::local_control::LocalControlBridge;
use crate::settings_view::SettingsSection;
use crate::workspace::{Workspace, WorkspaceAction};

static SPAWNER: OnceLock<BridgeSpawner> = OnceLock::new();

pub(super) fn set(spawner: BridgeSpawner) {
    let _ = SPAWNER.set(spawner);
}

pub(super) enum Notice {
    /// A phone showed the code and waits: the phone's name.
    Asking(String),
    /// A phone was let in: its name.
    Paired(String),
    /// A paired phone turned "Connect from anywhere" on or off: its name, and which.
    Route(String, bool),
}

pub(super) fn tell(notice: Notice) {
    let Some(spawner) = SPAWNER.get().cloned() else {
        return;
    };
    tokio::spawn(async move {
        let _ = spawner.spawn(move |_, ctx| show(notice, ctx)).await;
    });
}

fn show(notice: Notice, ctx: &mut ModelContext<LocalControlBridge>) {
    let front = ctx.windows().frontmost_window_id();
    let mut window_ids = ctx.window_ids().collect::<Vec<_>>();
    window_ids.sort_by_key(|window_id| Some(*window_id) != front);
    let Some(workspace) = window_ids.into_iter().find_map(|window_id| {
        ctx.views_of_type::<Workspace>(window_id)
            .and_then(|workspaces| workspaces.into_iter().next())
    }) else {
        return;
    };
    let (title, body, open) = match notice {
        Notice::Asking(name) => (
            "A phone wants to pair".to_owned(),
            format!(
                "\u{201c}{name}\u{201d} shows a code. Click the same code in Varp, Settings \u{203a} Remote Control."
            ),
            false,
        ),
        Notice::Paired(name) => (
            "Phone paired".to_owned(),
            format!(
                "\u{201c}{name}\u{201d} can now control this Mac. You can remove it in Settings \u{203a} Remote Control."
            ),
            false,
        ),
        Notice::Route(name, true) => (
            "Connect from anywhere is on".to_owned(),
            format!(
                "\u{201c}{name}\u{201d} turned it on: your paired phones now reach this Mac from any network. You can turn it off in Settings \u{203a} Remote Control."
            ),
            false,
        ),
        Notice::Route(name, false) => (
            "Connect from anywhere is off".to_owned(),
            format!(
                "\u{201c}{name}\u{201d} turned it off: phones reach this Mac on your network or over your VPN only."
            ),
            false,
        ),
    };
    workspace.update(ctx, |workspace, ctx| {
        if open {
            workspace.handle_action(&WorkspaceAction::ShowSettingsPage(SettingsSection::Phone), ctx);
        }
        ctx.send_desktop_notification(UserNotification::new(title, body, None), |_, error, _| {
            log::info!("pairing notice not shown: {error:?}");
        });
    });
}
