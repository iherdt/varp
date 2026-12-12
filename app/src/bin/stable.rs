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
// instead: production servers, and no telemetry, crash reporting or
// autoupdate. The app has its own name and identity (`Varp.app`, bundle ID
// `app.getvarp.mac`). It still shares `~/.warp`, `warp://` and the local
// control port with a stock Warp, so the two cannot run at once.

/// The parts of the app's identity. Keep in step with `BUNDLE_ID` for the
/// stable channel in `script/macos/bundle` and the bundle metadata in
/// `app/Cargo.toml`.
const APP_ID: (&str, &str, &str) = ("app", "getvarp", "mac");

/// The identity this build had while it was still called Warp.
#[cfg(target_os = "macos")]
const FORMER_APP_ID: &str = "dev.warp.Warp-Stable";

/// On the first launch under the new identity, brings along what the app kept
/// under the old one: its data folder (windows and tabs, history, MCP
/// servers) and its preferences. Everything is copied, so the old data stays
/// where it was. Keychain entries (the sign-in, and the Scripting switch) are
/// not touched: macOS ties them to the app that wrote them.
///
/// The new data folder is the marker: once it exists this does nothing.
#[cfg(target_os = "macos")]
fn carry_over_from_former_identity() {
    use std::path::Path;
    use std::process::Command;

    fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let target = to.join(entry.file_name());
            if kind.is_dir() {
                // Downloaded stock releases; this build never updates itself.
                if entry.file_name() == "autoupdate" {
                    continue;
                }
                copy_dir(&entry.path(), &target)?;
            } else if kind.is_file() {
                std::fs::copy(entry.path(), &target)?;
            }
        }
        Ok(())
    }

    let Some(home) = dirs::home_dir() else {
        return;
    };
    let app_id = format!("{}.{}.{}", APP_ID.0, APP_ID.1, APP_ID.2);
    let support = home.join("Library/Application Support");
    let old_data = support.join(FORMER_APP_ID);
    let new_data = support.join(&app_id);
    if new_data.exists() || !old_data.exists() {
        return;
    }

    // Copy next to the final place and rename, so a copy that stops halfway
    // is not taken for the real folder on the next launch.
    let staging = support.join(format!("{app_id}.carrying-over"));
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(err) = copy_dir(&old_data, &staging).and_then(|()| std::fs::rename(&staging, &new_data)) {
        eprintln!("Could not bring the app's data along from {}: {err}", old_data.display());
        let _ = std::fs::remove_dir_all(&staging);
        return;
    }

    let preferences = home.join("Library/Preferences");
    if preferences.join(format!("{FORMER_APP_ID}.plist")).exists()
        && !preferences.join(format!("{app_id}.plist")).exists()
    {
        let exported = new_data.join("former-preferences.plist");
        let export = Command::new("/usr/bin/defaults")
            .args(["export", FORMER_APP_ID])
            .arg(&exported)
            .status();
        if matches!(export, Ok(status) if status.success()) {
            let import = Command::new("/usr/bin/defaults")
                .args(["import", &app_id])
                .arg(&exported)
                .status();
            if !matches!(import, Ok(status) if status.success()) {
                eprintln!("Could not bring the app's preferences along from {FORMER_APP_ID}");
            }
        }
        let _ = std::fs::remove_file(&exported);
    }
}

fn main() -> Result<()> {
    // Only for a plain launch of the app. The binary also runs for the
    // command-line modes and, during the build, to write the settings schema,
    // possibly while the app under the old identity is still open and writing.
    #[cfg(target_os = "macos")]
    if std::env::args_os().count() == 1 {
        carry_over_from_former_identity();
    }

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
