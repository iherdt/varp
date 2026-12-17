//! The optional helper for Claude Code: it lets Claude Code report its
//! context and limits itself.
//!
//! Claude Code hands a JSON object with the session's model, context and rate
//! limits to the command that is set as its status line, and to nothing else.
//! The helper is a small shell script put in that place. It keeps the object
//! in `~/.varp/agents/claude/<session id>.json` and then runs the command
//! that was there before, with the same input: the person's own status line
//! looks as it did.
//!
//! Installing changes one value in Claude Code's `settings.json`, `command`
//! in `statusLine` (or adds `statusLine`), and leaves every other character
//! of the file as it is. Removing puts the former command back, unless
//! somebody has set another one since: then that one stays.
//!
//! Claude Code can be told to use another folder than `~/.claude`
//! (`CLAUDE_CONFIG_DIR`). Such folders have settings of their own; those that
//! are known are treated the same, each with its former command.

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use serde_json::value::RawValue;

use super::screen::id_of;

/// Reports of sessions that have not been seen for this long are removed.
const KEEP: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// The file beside the script with the command it runs afterwards. For
/// another folder than `~/.claude` its name follows after a dash.
const ORIGINAL: &str = "statusline-original";

/// The list of those other folders: a name and a path in each line.
const FOLDERS: &str = "folders";

const SCRIPT: &str = r#"#!/bin/sh
# Written by Varp. Claude Code runs this as its status line command and hands
# it the session's model, context and limits. It keeps them for Varp and then
# runs the status line command that was set before (statusline-original, with
# a name after it for another settings folder than ~/.claude).
# To take it away, use Varp, or put that command back into "statusLine" in
# Claude Code's settings.json.
dir=${0%/*}
input=$(cat)
id=${input#*\"session_id\":\"}
id=${id%%\"*}
case $id in
  "" | *[!0-9a-f-]*) ;;
  *)
    umask 077
    if printf '{"at":%s,"status":%s}\n' "$(date +%s)" "$input" > "$dir/.$id.$$"; then
      mv -f "$dir/.$id.$$" "$dir/$id.json"
    fi 2>/dev/null
    ;;
esac
original=$dir/statusline-original${1:+-$1}
if [ -s "$original" ]; then
  printf '%s' "$input" | /bin/sh -c "$(cat "$original")"
fi
"#;

/// Why something was not done, for the person.
#[derive(Debug)]
pub(crate) struct Problem(pub String);

impl From<std::io::Error> for Problem {
    fn from(err: std::io::Error) -> Self {
        Self(err.to_string())
    }
}

/// The helper in every settings folder of this Mac that is known.
pub(crate) struct Addon {
    /// Where the script and the reports are.
    dir: PathBuf,
    folders: Vec<Folder>,
}

/// A settings folder of Claude Code.
struct Folder {
    path: PathBuf,
    /// None for `~/.claude`.
    name: Option<String>,
}

/// Where the reports of Claude Code sessions are.
pub(super) fn reports(home: &Path) -> PathBuf {
    home.join(".varp").join("agents").join("claude")
}

impl Folder {
    fn other(path: PathBuf) -> Self {
        let name = Some(id_of(&path));
        Self { path, name }
    }

    fn settings(&self) -> PathBuf {
        self.path.join("settings.json")
    }

    fn original(&self) -> String {
        match &self.name {
            Some(name) => format!("{ORIGINAL}-{name}"),
            None => ORIGINAL.to_owned(),
        }
    }

    fn text(&self) -> Result<Option<String>, Problem> {
        match std::fs::read_to_string(self.settings()) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }

    /// The settings may be a link into somebody's dotfiles: the file it leads
    /// to is written. It is checked first, and replaced in one step.
    fn write_settings(&self, text: &str) -> Result<(), Problem> {
        serde_json::from_str::<Value>(text)
            .map_err(|err| Problem(format!("the changed settings would not be valid: {err}")))?;
        let path = std::fs::canonicalize(self.settings()).unwrap_or_else(|_| self.settings());
        let mode = std::fs::metadata(&path).map_or(0o600, |meta| meta.permissions().mode() & 0o777);
        write(&path, text, mode)
    }
}

impl Addon {
    /// `folders` are the settings folders that are known to be used.
    pub(crate) fn new(home: &Path, folders: impl IntoIterator<Item = PathBuf>) -> Self {
        let (dir, main) = (reports(home), home.join(".claude"));
        let remembered = std::fs::read_to_string(dir.join(FOLDERS)).unwrap_or_default();
        let remembered = remembered.lines().filter_map(|line| {
            let (name, path) = line.split_once('\t')?;
            Some(Folder {
                path: PathBuf::from(path),
                name: Some(name.to_owned()),
            })
        });
        let mut all = vec![Folder {
            path: main,
            name: None,
        }];
        for folder in remembered.chain(folders.into_iter().map(Folder::other)) {
            if !all.iter().any(|known| known.path == folder.path) {
                all.push(folder);
            }
        }
        all.retain(|folder| folder.path.is_dir());
        Self { dir, folders: all }
    }

    fn script(&self) -> PathBuf {
        self.dir.join("statusline")
    }

    /// What is set as Claude Code's command, quoted for the shell.
    fn command(&self, folder: &Folder) -> String {
        let script = self.script().display().to_string().replace('\'', r"'\''");
        match &folder.name {
            Some(name) => format!("'{script}' {name}"),
            None => format!("'{script}'"),
        }
    }

    fn is_set_in(&self, folder: &Folder) -> bool {
        let text = folder.text().ok().flatten().unwrap_or_default();
        command_in(&text).ok().flatten() == Some(self.command(folder))
    }

    /// Claude Code is used on this Mac.
    pub(crate) fn possible(&self) -> bool {
        !self.folders.is_empty()
    }

    /// In every folder: one that is new is offered again.
    pub(crate) fn installed(&self) -> bool {
        self.possible()
            && self.script().is_file()
            && self.folders.iter().all(|folder| self.is_set_in(folder))
    }

    /// Writes the script of this version of the app over an older one.
    pub(crate) fn refresh(&self) {
        let script = self.script();
        if std::fs::read_to_string(&script).is_ok_and(|text| text != SCRIPT)
            && let Err(err) = write(&script, SCRIPT, 0o700)
        {
            log::warn!(
                "the status line helper was not brought up to date: {}",
                err.0
            );
        }
    }

    pub(crate) fn install(&self) -> Result<(), Problem> {
        if !self.possible() {
            return Err(Problem(
                "Claude Code has no settings folder here".to_owned(),
            ));
        }
        self.forget(KEEP);
        std::fs::create_dir_all(&self.dir)?;
        std::fs::set_permissions(&self.dir, Permissions::from_mode(0o700))?;
        write(&self.script(), SCRIPT, 0o700)?;
        let others: String = self
            .folders
            .iter()
            .filter_map(|folder| {
                let name = folder.name.as_ref()?;
                Some(format!("{name}\t{}\n", folder.path.display()))
            })
            .collect();
        if !others.is_empty() {
            write(&self.dir.join(FOLDERS), &others, 0o600)?;
        }
        for folder in &self.folders {
            let text = folder.text()?.unwrap_or_else(|| "{}\n".to_owned());
            let before = command_in(&text)?;
            let command = self.command(folder);
            // Set before: the command that is kept is still the right one.
            if before.as_ref() == Some(&command) {
                continue;
            }
            write(
                &self.dir.join(folder.original()),
                before.as_deref().unwrap_or_default(),
                0o600,
            )?;
            folder.write_settings(&with_command(&text, &command)?)?;
        }
        Ok(())
    }

    pub(crate) fn remove(&self) -> Result<(), Problem> {
        for folder in &self.folders {
            let Some(text) = folder.text()? else { continue };
            if command_in(&text)? != Some(self.command(folder)) {
                continue;
            }
            let original = self.dir.join(folder.original());
            let original = std::fs::read_to_string(original).unwrap_or_default();
            folder.write_settings(&if original.is_empty() {
                without_status_line(&text)?
            } else {
                with_command(&text, &original)?
            })?;
        }
        // Sessions that run keep the old settings for a moment: the script
        // goes last, and what it needs with it.
        let kept = self.folders.iter().map(Folder::original);
        for name in kept.chain(["statusline".to_owned(), FOLDERS.to_owned()]) {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        self.forget(Duration::ZERO);
        Ok(())
    }

    /// Removes the reports that are older than `age`.
    fn forget(&self, age: Duration) {
        for entry in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let old = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|time| SystemTime::now().duration_since(time).ok())
                .is_some_and(|since| since >= age);
            if old && path.extension().is_some_and(|ext| ext == "json") {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

/// Writes a file in one step: it is never there half.
pub(super) fn write(path: &Path, text: &str, mode: u32) -> Result<(), Problem> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let new = path.with_file_name(format!(".{name}.varp-{}", std::process::id()));
    let written = std::fs::write(&new, text)
        .and_then(|()| std::fs::set_permissions(&new, Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(&new, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    Ok(written?)
}

type Members<'a> = BTreeMap<String, &'a RawValue>;

/// The members of an object, each as it stands in `text`.
fn members(text: &str) -> Result<Members<'_>, Problem> {
    serde_json::from_str(text)
        .map_err(|err| Problem(format!("Claude Code's settings could not be read: {err}")))
}

/// Where `part`, a slice of `text`, is in it.
fn span(text: &str, part: &str) -> std::ops::Range<usize> {
    let start = part.as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.len()
}

/// The status line command in Claude Code's settings.
fn command_in(text: &str) -> Result<Option<String>, Problem> {
    let Some(line) = members(text)?.get("statusLine").copied() else {
        return Ok(None);
    };
    Ok(serde_json::from_str::<Value>(line.get())
        .ok()
        .and_then(|line| Some(line["command"].as_str()?.to_owned())))
}

/// `text` with `command` as the status line command, and nothing else changed.
fn with_command(text: &str, command: &str) -> Result<String, Problem> {
    let quoted = Value::from(command).to_string();
    let whole = format!(r#"{{ "type": "command", "command": {quoted} }}"#);
    let all = members(text)?;
    let mut changed = text.to_owned();
    if let Some(line) = all.get("statusLine") {
        match members(line.get())
            .ok()
            .and_then(|line| line.get("command").copied())
        {
            Some(former) => changed.replace_range(span(text, former.get()), &quoted),
            None => changed.replace_range(span(text, line.get()), &whole),
        }
        return Ok(changed);
    }
    let open = text
        .find('{')
        .ok_or_else(|| Problem("Claude Code's settings are not an object".to_owned()))?;
    let comma = if all.is_empty() { "\n" } else { "," };
    changed.insert_str(open + 1, &format!("\n  \"statusLine\": {whole}{comma}"));
    Ok(changed)
}

/// `text` without the status line that was added: there was none before.
fn without_status_line(text: &str) -> Result<String, Problem> {
    let Some(line) = members(text)?.get("statusLine").copied() else {
        return Ok(text.to_owned());
    };
    let value = span(text, line.get());
    let problem = || Problem("the status line was not found in Claude Code's settings".to_owned());
    let key = text[..value.start]
        .rfind("\"statusLine\"")
        .ok_or_else(problem)?;
    let mut start = text[..key].trim_end().len();
    let mut end = value.end;
    let after = text[end..].trim_start();
    if after.starts_with(',') {
        end = text.len() - after.len() + 1;
    } else if text[..start].ends_with(',') {
        start -= 1;
    }
    Ok(format!("{}{}", &text[..start], &text[end..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::process::{Command, Stdio};

    const ID: &str = "11111111-2222-3333-4444-555555555555";

    fn home(settings: Option<&str>) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".claude")).unwrap();
        if let Some(settings) = settings {
            std::fs::write(home.path().join(".claude/settings.json"), settings).unwrap();
        }
        home
    }

    fn settings(home: &tempfile::TempDir) -> String {
        std::fs::read_to_string(home.path().join(".claude/settings.json")).unwrap()
    }

    /// Runs what is set as the status line, as Claude Code does.
    fn status_line(home: &tempfile::TempDir, input: &str) -> String {
        let command = command_in(&settings(home)).unwrap().unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
    }

    #[test]
    fn the_own_status_line_stays_and_the_report_is_kept() {
        let before = "{\n  \"model\": \"opus\",\n  \"statusLine\": {\n    \"type\": \"command\",\n    \"refreshInterval\": 300,\n    \"command\": \"printf 'mine: '; cat | wc -c | tr -d ' '\"\n  },\n  \"zeta\": 1, \"alpha\": [1,  2]\n}\n";
        let home = home(Some(before));
        let addon = Addon::new(home.path(), []);
        assert!(!addon.installed());
        addon.install().unwrap();
        addon.install().unwrap(); // a second time changes nothing
        assert!(addon.installed());
        let after = settings(&home);
        assert!(after.contains("\"refreshInterval\": 300"));
        assert!(after.ends_with("\"zeta\": 1, \"alpha\": [1,  2]\n}\n"));

        let input =
            format!(r#"{{"session_id":"{ID}","model":{{"display_name":"It's \"5\" %s"}}}}"#);
        assert_eq!(
            status_line(&home, &input),
            format!("mine: {}\n", input.len())
        );
        let report =
            std::fs::read_to_string(reports(home.path()).join(format!("{ID}.json"))).unwrap();
        let report: Value = serde_json::from_str(&report).unwrap();
        assert_eq!(
            report["status"],
            serde_json::from_str::<Value>(&input).unwrap()
        );
        assert!(report["at"].as_u64().unwrap() > 1_700_000_000);

        addon.remove().unwrap();
        assert!(!addon.installed());
        assert_eq!(settings(&home), before);
        assert_eq!(std::fs::read_dir(reports(home.path())).unwrap().count(), 0);
    }

    #[test]
    fn without_a_status_line_of_ones_own() {
        for before in [
            "{}\n",
            "{\n  \"model\": \"opus\"\n}\n",
            "{\"a\":{\"statusLine\":1},\"b\":2}",
        ] {
            let home = home(Some(before));
            let addon = Addon::new(home.path(), []);
            addon.install().unwrap();
            assert!(addon.installed(), "{before}");
            assert_eq!(
                status_line(&home, &format!(r#"{{"session_id":"{ID}"}}"#)),
                ""
            );
            assert!(reports(home.path()).join(format!("{ID}.json")).is_file());
            addon.remove().unwrap();
            let left: Value = serde_json::from_str(&settings(&home)).unwrap();
            assert_eq!(left, serde_json::from_str::<Value>(before).unwrap());
        }
        // No settings at all yet.
        let home = home(None);
        Addon::new(home.path(), []).install().unwrap();
        assert!(Addon::new(home.path(), []).installed());
    }

    #[test]
    fn another_settings_folder_keeps_its_own_command() {
        let home = home(Some(
            r#"{"statusLine":{"type":"command","command":"echo main"}}"#,
        ));
        let other = home.path().join("work claude");
        std::fs::create_dir(&other).unwrap();
        let file = other.join("settings.json");
        let before = r#"{"statusLine":{"type":"command","command":"echo work"}}"#;
        std::fs::write(&file, before).unwrap();

        Addon::new(home.path(), []).install().unwrap();
        // Seen later: it is offered again.
        let addon = Addon::new(home.path(), [home.path().join(".claude"), other.clone()]);
        assert!(!addon.installed());
        addon.install().unwrap();
        let command = command_in(&std::fs::read_to_string(&file).unwrap());
        let run = Command::new("/bin/sh")
            .args(["-c", &command.unwrap().unwrap()])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(run.stdout, b"work\n");
        assert_eq!(status_line(&home, ""), "main\n");

        // Remembered after a start of the app, before such a session runs.
        let addon = Addon::new(home.path(), []);
        assert!(addon.installed());
        addon.remove().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before);
        assert!(settings(&home).contains("echo main"));
        assert_eq!(std::fs::read_dir(reports(home.path())).unwrap().count(), 0);
    }

    #[test]
    fn a_command_that_was_set_since_stays() {
        let home = home(Some(r#"{"statusLine":{"type":"command","command":"one"}}"#));
        let addon = Addon::new(home.path(), []);
        addon.install().unwrap();
        let path = home.path().join(".claude/settings.json");
        std::fs::write(
            &path,
            r#"{"statusLine":{"type":"command","command":"two"}}"#,
        )
        .unwrap();
        assert!(!addon.installed());
        addon.remove().unwrap();
        assert_eq!(
            command_in(&settings(&home)).unwrap().as_deref(),
            Some("two")
        );
    }

    #[test]
    fn settings_that_cannot_be_read_are_left_alone() {
        let home = home(Some("{ \"a\": 1, // a remark\n }"));
        assert!(Addon::new(home.path(), []).install().is_err());
        assert_eq!(settings(&home), "{ \"a\": 1, // a remark\n }");
    }

    #[test]
    fn a_link_stays_a_link_and_odd_input_writes_nothing() {
        let home = home(None);
        let real = home.path().join("dotfiles.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, home.path().join(".claude/settings.json")).unwrap();
        Addon::new(home.path(), []).install().unwrap();
        assert!(
            std::fs::symlink_metadata(home.path().join(".claude/settings.json"))
                .unwrap()
                .is_symlink()
        );
        assert!(
            std::fs::read_to_string(&real)
                .unwrap()
                .contains("statusLine")
        );
        for input in ["", "{}", r#"{"session_id":"../../x"}"#] {
            assert_eq!(status_line(&home, input), "");
        }
        let written = std::fs::read_dir(reports(home.path())).unwrap().count();
        assert_eq!(written, 2); // the script and the kept command
    }
}
