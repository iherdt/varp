// On Windows, we don't want to display a console window when the application is running in release
// builds. See https://doc.rust-lang.org/reference/runtime.html#the-windows_subsystem-attribute.
#![cfg_attr(feature = "release_bundle", windows_subsystem = "windows")]

use anyhow::Result;
use warp_core::AppId;
use warp_core::channel::{Channel, ChannelConfig, ChannelState, OzConfig, WarpServerConfig};
use warp_features::{FeatureFlag, RELEASE_FLAGS};

// Personal build of the stable channel (see PATCHES.md).
//
// Upstream loads this channel's configuration from Warp's internal
// `warp-channel-config` generator. This fork uses a fixed configuration
// instead: production servers, and no telemetry, crash reporting or
// autoupdate. The app keeps the stable identity (bundle ID, `~/.warp`,
// `warp://`), so it can replace a stock install in place.
fn main() -> Result<()> {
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
                app_id: AppId::new("dev", "warp", "Warp-Stable"),
                logfile_name: "warp.log".into(),
                server_config: WarpServerConfig::production(),
                oz_config: OzConfig::production(),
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
