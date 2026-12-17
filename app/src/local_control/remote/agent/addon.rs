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

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use serde_json::value::RawValue;

/// Reports of sessions that have not been seen for this long are removed.
const KEEP: Duration = Duration::from_secs(14 * 24 * 60 * 60);

/// The file beside the script with the command it runs afterwards.
const ORIGINAL: &str = "statusline-original";

const SCRIPT: &str = r#"#!/bin/sh
# Written by Varp. Claude Code runs this as its status line command and hands
# it the session's model, context and limits. It keeps them for Varp and then
# runs the status line command that was set before (statusline-original).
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
if [ -s "$dir/statusline-original" ]; then
  printf '%s' "$input" | /bin/sh -c "$(cat "$dir/statusline-original")"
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

pub(crate) struct Addon {
    /// Where the script and the reports are.
    dir: PathBuf,
    settings: PathBuf,
}

/// Where the reports of Claude Code sessions are.
pub(super) fn reports(home: &Path) -> PathBuf {
    home.join(".varp").join("agents").join("claude")
}

impl Addon {
    pub(crate) fn new(home: &Path) -> Self {
        Self {
            dir: reports(home),
            settings: home.join(".claude").join("settings.json"),
        }
    }

    fn script(&self) -> PathBuf {
        self.dir.join("statusline")
    }

    /// What is set as Claude Code's command, quoted for the shell.
    fn command(&self) -> String {
        format!(
            "'{}'",
            self.script().display().to_string().replace('\'', r"'\''")
        )
    }

    /// Claude Code is used on this Mac.
    pub(crate) fn possible(&self) -> bool {
        self.settings.parent().is_some_and(Path::is_dir)
    }

    pub(crate) fn installed(&self) -> bool {
        self.script().is_file()
            && std::fs::read_to_string(&self.settings)
                .ok()
                .and_then(|text| command_in(&text).ok().flatten())
                .is_some_and(|command| command == self.command())
    }

    pub(crate) fn install(&self) -> Result<(), Problem> {
        if !self.possible() {
            return Err(Problem(
                "Claude Code has no settings folder here".to_owned(),
            ));
        }
        self.forget(KEEP);
        let text = match std::fs::read_to_string(&self.settings) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => "{}\n".to_owned(),
            Err(err) => return Err(err.into()),
        };
        let before = command_in(&text)?;
        std::fs::create_dir_all(&self.dir)?;
        std::fs::set_permissions(&self.dir, Permissions::from_mode(0o700))?;
        // Installed before: the command that is kept is still the right one.
        if before.as_deref() != Some(self.command().as_str()) {
            write(
                &self.dir.join(ORIGINAL),
                before.as_deref().unwrap_or_default(),
                0o600,
            )?;
        }
        write(&self.script(), SCRIPT, 0o700)?;
        let changed = with_command(&text, &self.command())?;
        if changed != text {
            self.write_settings(&changed)?;
        }
        Ok(())
    }

    pub(crate) fn remove(&self) -> Result<(), Problem> {
        let text = match std::fs::read_to_string(&self.settings) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if command_in(&text)?.as_deref() == Some(self.command().as_str()) {
            let original = std::fs::read_to_string(self.dir.join(ORIGINAL)).unwrap_or_default();
            let changed = if original.is_empty() {
                without_status_line(&text)?
            } else {
                with_command(&text, &original)?
            };
            self.write_settings(&changed)?;
        }
        // Sessions that run keep the old settings for a moment: the script
        // goes last, and its command with it.
        for name in ["statusline", ORIGINAL] {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        self.forget(Duration::ZERO);
        Ok(())
    }

    /// The settings may be a link into somebody's dotfiles: the file it leads
    /// to is written. It is checked first, and replaced in one step.
    fn write_settings(&self, text: &str) -> Result<(), Problem> {
        serde_json::from_str::<Value>(text)
            .map_err(|err| Problem(format!("the changed settings would not be valid: {err}")))?;
        let path = std::fs::canonicalize(&self.settings).unwrap_or_else(|_| self.settings.clone());
        let mode = std::fs::metadata(&path).map_or(0o600, |meta| meta.permissions().mode() & 0o777);
        write(&path, text, mode)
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
fn write(path: &Path, text: &str, mode: u32) -> Result<(), Problem> {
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
        let addon = Addon::new(home.path());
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
            let addon = Addon::new(home.path());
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
        Addon::new(home.path()).install().unwrap();
        assert!(Addon::new(home.path()).installed());
    }

    #[test]
    fn a_command_that_was_set_since_stays() {
        let home = home(Some(r#"{"statusLine":{"type":"command","command":"one"}}"#));
        let addon = Addon::new(home.path());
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
        assert!(Addon::new(home.path()).install().is_err());
        assert_eq!(settings(&home), "{ \"a\": 1, // a remark\n }");
    }

    #[test]
    fn a_link_stays_a_link_and_odd_input_writes_nothing() {
        let home = home(None);
        let real = home.path().join("dotfiles.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, home.path().join(".claude/settings.json")).unwrap();
        Addon::new(home.path()).install().unwrap();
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
