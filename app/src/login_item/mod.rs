//! Login-item registration — makes Warp start automatically when the user
//! signs in to their OS.
//!
//! The user-facing toggle and "already registered" bookkeeping live on
//! [`crate::terminal::general_settings::GeneralSettings`]. This module owns
//! the platform-specific register/unregister logic for each OS where the
//! feature is supported.

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(any(target_os = "macos", target_os = "windows"))]
use warp_core::channel::ChannelState;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use warpui::{AppContext, SingletonEntity as _};

#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::terminal::general_settings::GeneralSettings;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum When {
    AtStart,
    SwitchTurned,
}

/// Whether to add the app to the system's list (`true`), take it out (`false`), or leave the list alone.
///
/// The switch is off by default in Varp, and the app may be in the list all the same: added there by
/// hand, or by a version whose switch was on by default. So a start never takes it out.
fn to_do(is_on: bool, was_added: bool, when: When) -> Option<bool> {
    match when {
        When::SwitchTurned => Some(is_on),
        When::AtStart => (is_on && !was_added).then_some(true),
    }
}

/// Reconciles whether Warp is registered to launch at login with the user's
/// current preference.
///
/// Respects the existing `app_added_as_login_item` bookkeeping so a user who
/// removed Warp from their OS's startup UI isn't silently re-added — the
/// platform backends only run the registration flow when the setting was
/// explicitly re-toggled.
///
/// Skipped entirely when the `WARP_INTEGRATION` env var is set, so integration
/// tests never touch the user's real login items / registry. Also skipped for
/// non-release-bundle builds (e.g. `cargo run`), so developer machines don't
/// auto-launch `target/debug/{warp,openwarp,...}` at sign-in.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn maybe_register_app_as_login_item(when: When, ctx: &mut AppContext) {
    if std::env::var("WARP_INTEGRATION").is_ok() {
        log::debug!("Not registering as a login item in integration tests");
        return;
    }
    // Varp's own Mac builds are no release bundles in Warp's sense.
    if !ChannelState::is_release_bundle() && ChannelState::has_warp_server() {
        log::debug!("Not a release bundle, skipping login-item registration");
        return;
    }
    let settings = GeneralSettings::as_ref(ctx);
    let Some(add) = to_do(
        *settings.add_app_as_login_item,
        *settings.app_added_as_login_item,
        when,
    ) else {
        return;
    };
    #[cfg(target_os = "macos")]
    macos::register_app_as_login_item(add, ctx);
    #[cfg(target_os = "windows")]
    windows::register_app_as_login_item(add, ctx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_only_ever_adds() {
        assert_eq!(to_do(true, false, When::AtStart), Some(true));
        // Taken out of the system's list by hand: it stays out.
        assert_eq!(to_do(true, true, When::AtStart), None);
        // In the list, with the switch off: it stays in.
        assert_eq!(to_do(false, true, When::AtStart), None);
        assert_eq!(to_do(false, false, When::AtStart), None);
    }

    #[test]
    fn the_switch_always_does_what_it_says() {
        for was_added in [true, false] {
            assert_eq!(to_do(true, was_added, When::SwitchTurned), Some(true));
            assert_eq!(to_do(false, was_added, When::SwitchTurned), Some(false));
        }
    }
}
