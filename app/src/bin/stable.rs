// On Windows, we don't want to display a console window when the application is running in release
// builds. See https://doc.rust-lang.org/reference/runtime.html#the-windows_subsystem-attribute.
#![cfg_attr(feature = "release_bundle", windows_subsystem = "windows")]

use anyhow::Result;
use warp_core::AppId;
use warp_core::channel::{Channel, ChannelConfig, ChannelState, OzConfig, WarpServerConfig};
use warp_features::{FeatureFlag, RELEASE_FLAGS};

// Varp: this fork's build of the stable channel (see PATCHES.md).
//
// Upstream loads this channel's configuration from Warp's internal
// `warp-channel-config` generator. This fork uses a fixed configuration
// instead: no Warp servers at all (see `NO_SERVER`), and no telemetry,
// crash reporting or autoupdate. The app has its own name and identity (`Varp.app`, bundle ID
// `app.getvarp.mac`), its own folder in the home directory (`~/.varp`), its
// own link scheme (`varp://`) and its own local port, so it shares nothing
// with a Warp installed next to it.

/// The parts of the app's identity. Keep in step with `BUNDLE_ID` for the
/// stable channel in `script/macos/bundle` and the bundle metadata in
/// `app/Cargo.toml`.
#[cfg(target_os = "macos")]
const APP_ID: (&str, &str, &str) = ("app", "getvarp", "mac");
#[cfg(target_os = "linux")]
const APP_ID: (&str, &str, &str) = ("app", "getvarp", "linux");
#[cfg(target_os = "windows")]
const APP_ID: (&str, &str, &str) = ("app", "getvarp", "windows");
#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
const APP_ID: (&str, &str, &str) = ("app", "getvarp", "other");

/// Varp has no account and talks to no server of Warp's. Every address the
/// code would reach Warp at points to a name that never resolves (the
/// `.invalid` top-level domain is reserved for that, RFC 6761), so whatever
/// is left of sign-in, Warp Drive, AI, session sharing or "What's new" fails
/// on the spot instead of calling Warp.
const NO_SERVER: &str = "https://no-server.invalid";

fn no_server() -> WarpServerConfig {
    WarpServerConfig {
        server_root_url: NO_SERVER.into(),
        prewarmed_sandbox_control_url: None,
        rtc_server_url: "wss://no-server.invalid/graphql/v2".into(),
        session_sharing_server_url: None,
        firebase_auth_api_key: "".into(),
        iap_config: None,
    }
}

fn main() -> Result<()> {
    // Varp collects no usage data: nothing is recorded, kept or sent.
    warpui::telemetry::turn_off();
    // The build does not enable `release_bundle` (that would switch on
    // autoupdate, which would try to install stock releases over this build),
    // so the flags that ship in stable are enabled here, minus the ones that
    // need Warp's release infrastructure. `SshRemoteServer` is one of those:
    // it downloads a server binary published under the app's release tag, and
    // this build's tag has no published artifacts.
    let flags: Vec<FeatureFlag> = RELEASE_FLAGS
        .iter()
        .copied()
        .filter(|flag| {
            !matches!(
                flag,
                FeatureFlag::Autoupdate
                    | FeatureFlag::Changelog
                    | FeatureFlag::CrashReporting
                    | FeatureFlag::SshRemoteServer
            )
        })
        .collect();

    ChannelState::set(
        ChannelState::new(
            Channel::Stable,
            ChannelConfig {
                app_id: AppId::new(APP_ID.0, APP_ID.1, APP_ID.2),
                logfile_name: "varp.log".into(),
                server_config: no_server(),
                oz_config: OzConfig {
                    oz_root_url: NO_SERVER.into(),
                    workload_audience_url: None,
                },
                telemetry_config: None,
                crash_reporting_config: None,
                autoupdate_config: None,
                mcp_static_config: None,
            },
        )
        .with_additional_features(&flags),
    );

    warp::run()
}
