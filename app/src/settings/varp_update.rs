//! Fork (Varp): whether Varp looks for a new version (see `local_control::remote::update`).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::macros::define_settings_group;
use settings::{SupportedPlatforms, SyncToCloud};

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Default,
    JsonSchema,
    settings_value::SettingsValue,
)]
#[schemars(
    description = "How often Varp looks for a new version.",
    rename_all = "snake_case"
)]
pub enum UpdatesEvery {
    #[default]
    Day,
    Week,
}

impl UpdatesEvery {
    pub fn seconds(&self) -> u64 {
        match self {
            Self::Day => 24 * 60 * 60,
            Self::Week => 7 * 24 * 60 * 60,
        }
    }
}

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    Default,
    JsonSchema,
    settings_value::SettingsValue,
)]
#[schemars(
    description = "What Varp does with a new version.",
    rename_all = "snake_case"
)]
pub enum InstallUpdates {
    #[default]
    /// It shows the new version and waits for a click.
    Ask,
    /// It loads the new version and installs it when Varp is quit.
    OnQuit,
}

define_settings_group!(VarpUpdateSettings, settings: [
    check_for_new_versions: CheckForNewVersions {
        type: bool,
        default: true,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.check_for_new_versions",
        description: "Whether Varp looks at getvarp.app for a new version by itself.",
    },
    check_for_new_versions_every: CheckForNewVersionsEvery {
        type: UpdatesEvery,
        default: UpdatesEvery::Day,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.check_for_new_versions_every",
        description: "How often Varp looks for a new version: every day or every week.",
    },
    install_new_versions: InstallNewVersions {
        type: InstallUpdates,
        default: InstallUpdates::Ask,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.install_new_versions",
        description: "What Varp does with a new version: ask (it waits for a click) or on_quit (it installs it when Varp is quit). It never restarts by itself.",
    },
]);
