//! OpenCode, through a plugin for its terminal that writes the open format
//! (`live`).
//!
//! OpenCode finds a plugin by its folder, so nothing in its settings is
//! changed: turning it on writes one file, turning it off removes it. The
//! file is only ever written after a click of the person, and only a file
//! that Varp wrote is replaced or removed.

use std::path::{Path, PathBuf};

use super::addon::{Problem, write};

const PLUGIN: &str = include_str!("opencode/tui.js");

/// How the plugin begins, in every version of it.
const OURS: &str = "// Written by Varp.";

pub(super) struct Plugin {
    /// OpenCode's own folder for settings.
    config: PathBuf,
    /// Where it keeps its data: there after the first start.
    data: PathBuf,
}

impl Plugin {
    pub(super) fn new(home: &Path) -> Self {
        Self {
            config: home.join(".config/opencode"),
            data: home.join(".local/share/opencode"),
        }
    }

    fn file(&self) -> PathBuf {
        self.config.join("plugins/varp/tui.js")
    }

    fn written(&self) -> Option<String> {
        std::fs::read_to_string(self.file()).ok()
    }

    /// Whether OpenCode is used on this Mac.
    pub(super) fn possible(&self) -> bool {
        self.config.is_dir() || self.data.is_dir()
    }

    pub(super) fn installed(&self) -> bool {
        self.written().is_some_and(|text| text.starts_with(OURS))
    }

    /// Brings a plugin that is on to this version.
    pub(super) fn refresh(&self) {
        if self.installed()
            && let Err(err) = self.install()
        {
            log::warn!("the plugin for OpenCode was not updated: {}", err.0);
        }
    }

    pub(super) fn install(&self) -> Result<(), Problem> {
        let file = self.file();
        match self.written() {
            Some(text) if text == PLUGIN => return Ok(()),
            Some(text) if !text.starts_with(OURS) => return Err(not_ours(&file)),
            None if file.exists() => return Err(not_ours(&file)),
            _ => {}
        }
        std::fs::create_dir_all(file.parent().unwrap_or(&self.config))?;
        write(&file, PLUGIN, 0o644)
    }

    pub(super) fn remove(&self) -> Result<(), Problem> {
        let file = self.file();
        if !self.installed() {
            return Ok(());
        }
        std::fs::remove_file(&file)?;
        // Only when nothing else is in there.
        if let Some(folder) = file.parent() {
            let _ = std::fs::remove_dir(folder);
        }
        Ok(())
    }
}

fn not_ours(file: &Path) -> Problem {
    Problem(format!("{} is not from Varp", file.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_plugin_comes_and_goes() {
        let home = std::env::temp_dir().join(format!("varp-opencode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let plugin = Plugin::new(&home);
        assert!(!plugin.possible() && !plugin.installed());
        plugin.refresh();
        assert!(!home.exists());

        std::fs::create_dir_all(&plugin.config).unwrap();
        assert!(plugin.possible());
        plugin.install().unwrap();
        assert!(plugin.installed());
        assert_eq!(plugin.written().as_deref(), Some(PLUGIN));
        // One of an older version is brought up to date.
        std::fs::write(plugin.file(), format!("{OURS} Once.")).unwrap();
        plugin.refresh();
        assert_eq!(plugin.written().as_deref(), Some(PLUGIN));
        plugin.remove().unwrap();
        assert!(!plugin.installed() && !plugin.file().parent().unwrap().exists());
        plugin.remove().unwrap();

        // Somebody else's stays.
        std::fs::create_dir_all(plugin.file().parent().unwrap()).unwrap();
        std::fs::write(plugin.file(), "export default {}").unwrap();
        assert!(!plugin.installed());
        assert!(plugin.install().is_err());
        plugin.remove().unwrap();
        assert_eq!(plugin.written().as_deref(), Some("export default {}"));
        std::fs::remove_dir_all(home).unwrap();
    }
}
