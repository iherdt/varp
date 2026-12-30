//! Fork (Varp): keeping the computer awake, and Varp's item in the menu bar (see
//! `local_control::remote::desk`).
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
    description = "When Varp keeps the computer from going to sleep.",
    rename_all = "snake_case"
)]
pub enum KeepAwake {
    #[default]
    /// The computer sleeps as its own settings say.
    Never,
    /// While an agent in one of the tabs is working.
    Agents,
    /// As long as Varp is open.
    Open,
}

impl KeepAwake {
    pub const ALL: [Self; 3] = [Self::Never, Self::Agents, Self::Open];

    pub fn as_dropdown_label(&self) -> &str {
        match self {
            Self::Never => "Never",
            Self::Agents => "While an agent is working",
            Self::Open => "While Varp is open",
        }
    }
}

define_settings_group!(VarpDeskSettings, settings: [
    keep_awake: KeepAwakeSetting {
        type: KeepAwake,
        default: KeepAwake::Never,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.keep_awake",
        description: "When Varp keeps the computer from going to sleep: never, while an agent is working, or while Varp is open. The screen may still turn off.",
    },
    keep_awake_on_battery: KeepAwakeOnBattery {
        type: bool,
        default: false,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.keep_awake_on_battery",
        description: "Whether Varp keeps the computer awake on battery power as well.",
    },
    show_in_menu_bar: ShowInMenuBar {
        type: bool,
        default: false,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.show_in_menu_bar",
        description: "Whether Varp shows an item in the menu bar: how many agents work and how many wait, and their tabs.",
    },
]);
