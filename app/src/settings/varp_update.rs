//! Fork (Varp): whether Varp looks for a new version (see `local_control::remote::update`).
use settings::macros::define_settings_group;
use settings::{SupportedPlatforms, SyncToCloud};

define_settings_group!(VarpUpdateSettings, settings: [
    check_for_new_versions: CheckForNewVersions {
        type: bool,
        default: true,
        supported_platforms: SupportedPlatforms::MAC,
        sync_to_cloud: SyncToCloud::Never,
        surface: settings::SettingSurfaces::GUI,
        private: false,
        toml_path: "general.check_for_new_versions",
        description: "Whether Varp looks once a day at getvarp.app for a new version (it never installs one itself).",
    },
]);
