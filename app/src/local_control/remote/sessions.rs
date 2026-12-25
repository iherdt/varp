//! Finds the Claude Code session that runs in a pane.
//!
//! Everything used here is Claude Code's own or the system's: nothing has to
//! be set up for it. Claude Code keeps one small record for every running
//! session in `~/.claude/sessions/<pid>.json` (its process id, its session id,
//! the name it shows). A pane leads to one of them in two ways, tried in this
//! order:
//!
//! 1. The session's process runs in what the pane shows: below its shell, or
//!    in the window that tmux, screen or another keeper of sessions shows
//!    there (`keeper`).
//! 2. The pane shows the session from further away (mosh or ssh to this same
//!    Mac), or it is not known which window is in view: Claude Code draws the
//!    session's name into the border of its prompt, and exactly one running
//!    session has that name.
//!
//! A session on another machine has no record here and is not found; `far`
//! asks that machine.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value;

use super::keeper::{Look, Seen};

/// One running Claude Code session, from its record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Record {
    pub pid: u32,
    pub session: String,
    /// `session:@window.%pane` when it runs in tmux.
    pub tmux: String,
    pub name: String,
    /// The folder it runs in.
    pub cwd: String,
    /// What it is doing, in Claude Code's word (`busy`, `idle`). Empty when the record does
    /// not say.
    pub status: String,
    /// When that last changed, in milliseconds since 1970. 0 when the record does not say.
    pub updated: u64,
    /// It was started by a program and not for a person to type into (`claude -p`).
    pub helper: bool,
    /// Claude Code's folder it belongs to, when it is another one than `~/.claude`.
    pub config: Option<PathBuf>,
    /// The version of Claude Code it was started with. Empty when the record does not say.
    pub version: String,
    /// The newer version that is installed by now: the session gets it when it is started again.
    pub update: Option<String>,
    /// The background session of Claude Code's own that it is (`jobId`).
    pub job: Option<String>,
    /// The background session that its conversation went on in (`parkedJobId`): what this record
    /// says is over.
    pub parked: Option<String>,
    /// No terminal shows it (`unwatched`).
    pub unwatched: bool,
    /// It was started ahead of time, for a session to come (`spare`).
    pub spare: bool,
    /// When the session began in its process, in milliseconds since 1970 (`startedAt`). 0 when
    /// the record does not say.
    pub started: u64,
    /// For a session of another machine that runs in tmux: whether a client of that tmux shows
    /// its pane now. `None` when that was not asked or cannot be told (it is not in tmux, its
    /// tmux did not answer). Claude Code does not write this: the list of a far machine adds it.
    pub on_client: Option<bool>,
}

/// A process begins a moment before its session says so, by clocks that differ in how exact they
/// are. A number that went to another process went there much later than this.
const SAME_START: u64 = 5_000;

/// Whether the system wrote down when a process began (macOS). Elsewhere that time is worked out
/// from the clock as it is now, and a clock that was set since moves it.
pub(super) const START_IS_KEPT: bool = cfg!(target_os = "macos");

/// The process that has the number of a record now.
pub(super) struct Holder<'a> {
    /// When it was started, in milliseconds since 1970, where that is known.
    pub started: Option<u64>,
    /// Whether that time is one the system wrote down (see [`START_IS_KEPT`]).
    pub exact: bool,
    /// The program it is, as `ps` names it.
    pub program: &'a str,
}

/// Whether the number in a record has gone to another process: the session ended without its
/// record being removed, and what has its number now was started after the record last changed.
/// Where that time is not exact, a program that may be Claude Code (`claude`, or the `node` that
/// runs it) is still taken for the session's own. A record that does not say when it began, or a
/// process whose start is not known, says nothing: then the record counts as before.
pub(super) fn went_to_another(record: &Record, holder: &Holder<'_>) -> bool {
    let (Some(started), true) = (holder.started, record.started > 0) else {
        return false;
    };
    let last = record.started.max(record.updated);
    let may_be_claude = Path::new(holder.program)
        .file_name()
        .is_some_and(|name| name == "claude" || name == "node");
    started > last.saturating_add(SAME_START) && (holder.exact || !may_be_claude)
}

impl Record {
    /// Whether its conversation is one that goes on in it.
    pub(super) fn is_live(&self) -> bool {
        self.parked.is_none() && !self.spare
    }
}

/// The version `installed` when it is a newer one than `running`.
pub(super) fn newer(running: &str, installed: &str) -> Option<String> {
    let parts = |version: &str| -> Option<Vec<u64>> {
        let parts: Option<Vec<u64>> = version.split('.').map(|part| part.parse().ok()).collect();
        parts.filter(|parts| parts.len() == 3)
    };
    (parts(installed)? > parts(running)?).then(|| installed.to_owned())
}

/// The version of Claude Code installed on this computer: from where its command leads (the
/// native installer names the file by the version), or from the package it belongs to.
fn installed(home: &Path) -> Option<String> {
    let command = [
        home.join(".local/bin/claude"),
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
    ]
    .into_iter()
    .find(|command| command.exists())?;
    // One step only: the file named by the version may be a link itself, to a
    // program that is called `claude` again.
    let named = std::fs::read_link(&command)
        .ok()
        .and_then(|to| Some(to.file_name()?.to_str()?.to_owned()))
        .filter(|name| newer("0.0.0", name).is_some());
    if named.is_some() {
        return named;
    }
    let command = command.canonicalize().ok()?;
    command
        .ancestors()
        .skip(1)
        .take(3)
        .find_map(|folder| std::fs::read(folder.join("package.json")).ok())
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|package| package["name"] == "@anthropic-ai/claude-code")
        .and_then(|package| package["version"].as_str().map(str::to_owned))
}

impl Record {
    /// Claude Code's own file with what it keeps about the account.
    pub(super) fn config_file(&self, home: &Path) -> PathBuf {
        self.config.as_deref().unwrap_or(home).join(".claude.json")
    }
}

/// A process: its parent and the path it was started from.
pub(super) type Processes = HashMap<u32, (u32, String)>;

/// The records in every folder Claude Code is known to use.
pub(super) fn records(home: &Path, processes: &Processes) -> Vec<Record> {
    let mut found = records_in(&home.join(".claude"), None);
    learn_folders(processes, &found);
    for folder in other_folders() {
        found.extend(records_in(&folder, Some(&folder)));
    }
    // A session that ended without its record being removed leaves its number behind, and
    // another process gets it later. Such a record says nothing about what runs now.
    found.retain(|record| {
        let Some((_, program)) = processes.get(&record.pid) else {
            return true;
        };
        if record.started == 0 {
            return true;
        }
        let holder = Holder {
            started: started(record.pid),
            exact: START_IS_KEPT,
            program,
        };
        !went_to_another(record, &holder)
    });
    if let Some(installed) = installed(home) {
        for record in &mut found {
            record.update = newer(&record.version, &installed);
        }
    }
    found
}

fn records_in(folder: &Path, config: Option<&Path>) -> Vec<Record> {
    let Ok(entries) = std::fs::read_dir(folder.join("sessions")) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .filter_map(|entry| std::fs::read(entry.path()).ok())
        .filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter_map(|value| record(&value))
        .map(|record| Record {
            config: config.map(Path::to_owned),
            ..record
        })
        .collect()
}

/// Folders other than `~/.claude` that running sessions were started with
/// (`CLAUDE_CONFIG_DIR`), and the processes that were asked for theirs.
static FOLDERS: Mutex<(Vec<PathBuf>, BTreeSet<u32>)> = Mutex::new((Vec::new(), BTreeSet::new()));

fn other_folders() -> Vec<PathBuf> {
    FOLDERS
        .lock()
        .map(|known| known.0.clone())
        .unwrap_or_default()
}

/// Every folder in which Claude Code keeps sessions, as far as is known.
pub(super) fn folders(home: &Path) -> Vec<PathBuf> {
    let mut folders = vec![home.join(".claude")];
    folders.extend(other_folders());
    folders
}

/// Looks once at each running `claude` that has no record in `~/.claude`:
/// its environment says which folder it uses.
fn learn_folders(processes: &Processes, records: &[Record]) {
    let Ok(mut known) = FOLDERS.lock() else {
        return;
    };
    known.1.retain(|pid| processes.contains_key(pid));
    let new: Vec<String> = processes
        .iter()
        .filter(|(pid, (_, command))| {
            Path::new(command)
                .file_name()
                .is_some_and(|name| name == "claude")
                && !known.1.contains(pid)
                && !records.iter().any(|record| record.pid == **pid)
        })
        .map(|(pid, _)| pid.to_string())
        .collect();
    if new.is_empty() {
        return;
    }
    let Ok(output) = Command::new("/bin/ps")
        .args(["-E", "-ww", "-o", "command=", "-p", &new.join(",")])
        .output()
    else {
        return;
    };
    known
        .1
        .extend(new.iter().filter_map(|pid| pid.parse::<u32>().ok()));
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some(folder) = folder_in(line) {
            if folder.is_absolute() && folder.is_dir() && !known.0.contains(&folder) {
                known.0.push(folder);
            }
        }
    }
}

/// `CLAUDE_CONFIG_DIR` in a command line followed by its environment, as `ps
/// -E` prints it: the value goes on to the next ` NAME=`.
fn folder_in(line: &str) -> Option<PathBuf> {
    let (_, rest) = line.split_once(" CLAUDE_CONFIG_DIR=")?;
    let is_next = |at: usize| {
        let name = rest[at + 1..].split(['=', ' ']).next().unwrap_or_default();
        !name.is_empty()
            && rest[at + 1 + name.len()..].starts_with('=')
            && name.bytes().all(|b| b == b'_' || b.is_ascii_alphanumeric())
    };
    let end = rest
        .match_indices(' ')
        .map(|(at, _)| at)
        .find(|at| is_next(*at))
        .unwrap_or(rest.len());
    let value = rest[..end].trim_end_matches('/');
    (!value.is_empty()).then(|| PathBuf::from(value))
}

/// A record as Claude Code writes it.
pub(super) fn record(value: &Value) -> Option<Record> {
    Some(Record {
        pid: u32::try_from(value["pid"].as_u64()?).ok()?,
        session: value["sessionId"].as_str()?.to_owned(),
        tmux: value["tmux"].as_str().unwrap_or_default().to_owned(),
        name: value["name"].as_str().unwrap_or_default().to_owned(),
        cwd: value["cwd"].as_str().unwrap_or_default().to_owned(),
        status: value["status"].as_str().unwrap_or_default().to_owned(),
        updated: value["statusUpdatedAt"]
            .as_u64()
            .or_else(|| value["updatedAt"].as_u64())
            .unwrap_or_default(),
        // A background session is one that somebody types into, too.
        helper: value["kind"]
            .as_str()
            .is_some_and(|kind| !matches!(kind, "interactive" | "bg")),
        config: None,
        version: value["version"].as_str().unwrap_or_default().to_owned(),
        update: None,
        job: value["jobId"].as_str().map(str::to_owned),
        parked: value["parkedJobId"].as_str().map(str::to_owned),
        unwatched: value["unwatched"].as_bool().unwrap_or_default(),
        spare: value["spare"].as_bool().unwrap_or_default(),
        started: value["startedAt"].as_u64().unwrap_or_default(),
        on_client: None,
    })
}

/// The name Claude Code draws into the border above its prompt:
/// `──────────────── NAME ─`. None for any other row.
pub(super) fn name_in_border(row: &str) -> Option<&str> {
    let row = row.trim().trim_end_matches('\u{2500}').trim_end();
    let (line, name) = row.rsplit_once("\u{2500} ")?;
    // Claude Code puts marks before the name, such as "↯" in fast mode.
    let mut name = name.trim();
    while let Some((mark, rest)) = name.split_once(char::is_whitespace)
        && !mark.chars().any(char::is_alphanumeric)
    {
        name = rest.trim_start();
    }
    let drawn = line.chars().count() >= 3 && line.chars().all(|c| c == '\u{2500}');
    (drawn && !name.is_empty() && !name.contains('\u{2500}')).then_some(name)
}

/// The name in the border of the prompt on a screen, given its rows. The
/// rows may carry colours and other escape sequences; the name is looked for
/// in their plain text. The lowest border with a name wins.
pub(super) fn name_on_screen(rows: &[String]) -> Option<String> {
    rows.iter()
        .rev()
        .find_map(|row| name_in_border(&plain(row)).map(str::to_owned))
}

/// A row without its escape sequences.
fn plain(row: &str) -> String {
    let mut text = String::with_capacity(row.len());
    let mut chars = row.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            text.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters, then one final character.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&c) {
                        break;
                    }
                }
            }
            // OSC: up to BEL or ESC \.
            Some(']') => {
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\u{1b}' {
                        chars.next();
                        break;
                    }
                }
            }
            // A character set: one more character.
            Some('(' | ')') => {
                chars.next();
            }
            _ => {}
        }
    }
    text
}

/// The session that a pane with this shell shows.
pub(super) fn resolve(look: &Look, shell: Option<u32>, seen: &Seen) -> Option<Record> {
    let running = |record: &&Record| record.is_live() && look.processes.contains_key(&record.pid);
    let live: Vec<&Record> = look.records.iter().filter(running).collect();
    let is_named =
        |record: &&Record| !record.name.is_empty() && Some(&record.name) == seen.named.as_ref();
    if let Some(shell) = shell {
        // A session may have started others (`claude -p` in a step of its own): the pane shows
        // the one a person types into, the outermost.
        let found = look.find(
            shell,
            seen,
            |place| {
                let inside = live.iter().filter(|record| place.has(record.pid));
                inside
                    .min_by_key(|record| (record.helper, look.first(record.pid, place)))
                    .copied()
            },
            |record| is_named(&record),
        );
        if let Some((record, _)) = found {
            return Some(record.clone());
        }
    }
    let mut named = live
        .iter()
        .filter(|record| is_named(record) && !record.helper);
    match (named.next(), named.next()) {
        (Some(record), None) => Some((*record).clone()),
        _ => None,
    }
}

fn look_at(pid: u32, what: sysinfo::ProcessRefreshKind) -> sysinfo::System {
    let mut system = sysinfo::System::new();
    system.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::Some(&[sysinfo::Pid::from_u32(pid)]),
        true,
        what,
    );
    system
}

/// When a process was started, in milliseconds since 1970. Asked for this one process: `sysinfo`
/// goes through the list of all of them first, and a look asks some fifty times.
#[cfg(target_os = "macos")]
pub(super) fn started(pid: u32) -> Option<u64> {
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: zeros are a value of what is asked for, which is as large as is said and written to
    // only during the call.
    let (got, said) = unsafe {
        let mut said: libc::proc_bsdinfo = std::mem::zeroed();
        let to = (&raw mut said).cast();
        let got = libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, to, size);
        (got, said)
    };
    if got == size {
        return Some(said.pbi_start_tvsec * 1000);
    }
    // The process of another user, as that of an agent started with `sudo`: the system says no
    // more of it than that it is there. It has not ended, so this is 0, as `sysinfo` has it.
    let is_there = std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    is_there.then_some(0)
}

/// When a process was started, in milliseconds since 1970.
#[cfg(not(target_os = "macos"))]
pub(super) fn started(pid: u32) -> Option<u64> {
    let system = look_at(pid, sysinfo::ProcessRefreshKind::nothing());
    Some(system.process(sysinfo::Pid::from_u32(pid))?.start_time() * 1000)
}

/// Whether the session of a record has ended: its process is gone, or (where the time of a start
/// is exact) its number has gone to another process. The one sure sign that an agent is gone.
pub(super) fn has_ended(record: &Record) -> bool {
    let holder = Holder {
        started: started(record.pid),
        exact: START_IS_KEPT,
        // Not looked up here: without it only an exact time tells.
        program: "claude",
    };
    holder.started.is_none() || went_to_another(record, &holder)
}

/// The name of the program a process runs, as the system has it.
pub(super) fn program(pid: u32) -> Option<String> {
    let system = look_at(pid, sysinfo::ProcessRefreshKind::nothing());
    let name = system.process(sysinfo::Pid::from_u32(pid))?.name();
    Some(name.to_string_lossy().into_owned())
}

/// Whether a start that was noted before and the one found now are of the same process.
fn same_start(was: u64, now: Option<u64>) -> bool {
    now.is_some_and(|now| now.abs_diff(was) <= SAME_START)
}

/// Whether what has a number now is the process that had it before. `started` and `program`
/// are what was noted of it then, `now` what the number has now: when it was started (`None`
/// when no process has the number) and the program it is.
///
/// Where the system wrote down when a process began (`exact`), that time says it. Elsewhere the
/// time is worked out from the clock as it is now, and a clock that is set anew moves the start
/// of every process: there the program says it, and the time is not compared at all. A program
/// that is not known says nothing, and then the process counts as the same.
fn same_process(
    exact: bool,
    (started, program): (u64, Option<&str>),
    now: (Option<u64>, Option<&str>),
) -> bool {
    match now {
        (None, _) => false,
        (now, _) if exact => same_start(started, now),
        (Some(_), Some(now)) => program.is_none_or(|program| program == now),
        (Some(_), None) => true,
    }
}

/// Whether the process `pid` still runs that was started at `started` (milliseconds since 1970)
/// and was the program `program` (see [`program`]) then: it has not ended, and its number has
/// not gone to another process.
pub(super) fn still_runs(pid: u32, started: u64, program: Option<&str>) -> bool {
    let now = self::started(pid);
    // Only asked for where it decides.
    let is = match START_IS_KEPT {
        true => None,
        false => self::program(pid),
    };
    same_process(START_IS_KEPT, (started, program), (now, is.as_deref()))
}

/// The folder a process is in, and when it was started.
pub(super) fn folder_and_start(pid: u32) -> Option<(String, u64)> {
    let cwd = sysinfo::ProcessRefreshKind::nothing().with_cwd(sysinfo::UpdateKind::Always);
    let system = look_at(pid, cwd);
    let process = system.process(sysinfo::Pid::from_u32(pid))?;
    let cwd = process
        .cwd()
        .map(|cwd| cwd.to_string_lossy().into_owned())
        .unwrap_or_default();
    Some((cwd, process.start_time() * 1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(pid: u32, session: &str, tmux: &str, name: &str) -> Record {
        Record {
            pid,
            session: session.to_owned(),
            tmux: tmux.to_owned(),
            name: name.to_owned(),
            cwd: String::new(),
            status: String::new(),
            updated: 0,
            helper: false,
            config: None,
            version: String::new(),
            update: None,
            job: None,
            parked: None,
            unwatched: false,
            spare: false,
            started: 0,
            on_client: None,
        }
    }

    /// A record whose session ended without removing it, and whose number another process has
    /// by now, is not a running session.
    #[test]
    fn a_number_that_went_to_another_process() {
        const BEGAN: u64 = 1_797_500_000_000;
        let mut fern = record(700, "fern", "", "FERN");
        fern.started = BEGAN;
        fern.updated = BEGAN + 60_000;
        let held = |started: Option<u64>, exact: bool, program: &'static str| {
            went_to_another(
                &fern,
                &Holder {
                    started,
                    exact,
                    program,
                },
            )
        };
        // Its own process began a moment before the session says so.
        assert!(!held(Some(BEGAN - 1_000), true, "claude"));
        assert!(!held(Some(BEGAN + 1_000), true, "claude"));
        // Started after the record last changed: another process, whatever it is called.
        assert!(held(Some(BEGAN + 3_600_000), true, "/usr/bin/vim"));
        assert!(held(Some(BEGAN + 3_600_000), true, "claude"));
        // After it began but before it last changed: the session wrote that itself.
        assert!(!held(Some(BEGAN + 30_000), true, "/usr/bin/vim"));
        // A time worked out from a clock that may have been set: a `claude` stays the session's.
        assert!(held(Some(BEGAN + 3_600_000), false, "/usr/bin/vim"));
        assert!(!held(
            Some(BEGAN + 3_600_000),
            false,
            "/home/me/.local/bin/claude"
        ));
        assert!(!held(Some(BEGAN + 3_600_000), false, "node"));
        // Not known is not gone.
        assert!(!held(None, true, "/usr/bin/vim"));
        fern.started = 0;
        let holder = Holder {
            started: Some(BEGAN + 3_600_000),
            exact: true,
            program: "/usr/bin/vim",
        };
        assert!(!went_to_another(&fern, &holder));
    }

    #[test]
    fn the_record_says_when_its_session_began() {
        let read = |text: &str| super::record(&serde_json::from_str(text).unwrap()).unwrap();
        let said = read(r#"{"pid":52,"sessionId":"s","startedAt":1797500000000}"#);
        assert_eq!(said.started, 1_797_500_000_000);
        assert_eq!(read(r#"{"pid":52,"sessionId":"s"}"#).started, 0);
    }

    #[test]
    fn a_process_is_known_again_by_its_start() {
        assert!(same_start(1_000_000, Some(1_000_000)));
        assert!(same_start(1_000_000, Some(1_002_000)));
        // The number went to a process that was started later, or the process has ended.
        assert!(!same_start(1_000_000, Some(1_900_000)));
        assert!(!same_start(1_000_000, None));
        // This very process.
        let me = std::process::id();
        let began = started(me).expect("this process runs");
        let name = program(me);
        assert!(name.as_deref().is_some_and(|name| !name.is_empty()));
        assert!(still_runs(me, began, name.as_deref()));
        assert!(still_runs(me, began, None));
        // Another start: another process where that time is exact, and the same program where
        // it is not.
        let later = still_runs(me, began + 3_600_000, name.as_deref());
        assert_eq!(later, !START_IS_KEPT);
    }

    /// Asked for one process alone, macOS says of it what `sysinfo` says.
    #[cfg(target_os = "macos")]
    #[test]
    fn when_a_process_was_started() {
        let me = std::process::id();
        let (_, began) = folder_and_start(me).expect("this process runs");
        assert_eq!(started(me), Some(began));
        // The first process of all is another user's: it runs, whatever else is said of it.
        assert!(started(1).is_some());
        // A number that no process has, and that of one that has ended.
        assert_eq!(started(4_000_000), None);
        let mut ended = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        ended.wait().unwrap();
        assert_eq!(started(ended.id()), None);
    }

    /// Where the time a process began is worked out from the clock as it is now, a clock that
    /// is set anew moves it. That must not end every agent that is followed: there the program
    /// says whether it is still the same process.
    #[test]
    fn a_clock_that_is_set_anew_does_not_end_a_process() {
        const BEGAN: u64 = 1_797_500_000_000;
        const HOUR: u64 = 3_600_000;
        let codex = (BEGAN, Some("codex"));
        // The system wrote the time down: it says it, whatever the program is called.
        assert!(same_process(true, codex, (Some(BEGAN), Some("codex"))));
        assert!(same_process(true, codex, (Some(BEGAN), None)));
        assert!(!same_process(
            true,
            codex,
            (Some(BEGAN + HOUR), Some("codex"))
        ));
        // It did not: the clock was set an hour on or back, and the process is the same.
        assert!(same_process(
            false,
            codex,
            (Some(BEGAN + HOUR), Some("codex"))
        ));
        assert!(same_process(
            false,
            codex,
            (Some(BEGAN - HOUR), Some("codex"))
        ));
        // Another program has the number now.
        assert!(!same_process(false, codex, (Some(BEGAN), Some("sleep"))));
        assert!(!same_process(
            false,
            codex,
            (Some(BEGAN + HOUR), Some("sleep"))
        ));
        // Not known what it was, or what it is: not known is not gone.
        assert!(same_process(
            false,
            (BEGAN, None),
            (Some(BEGAN + HOUR), Some("sleep"))
        ));
        assert!(same_process(false, codex, (Some(BEGAN + HOUR), None)));
        // No process has the number: it has ended, on every system.
        assert!(!same_process(false, codex, (None, None)));
        assert!(!same_process(true, codex, (None, None)));
    }

    #[test]
    fn a_newer_version_is_installed() {
        let some = |version: &str| Some(version.to_owned());
        assert_eq!(newer("2.1.99", "2.1.354"), some("2.1.354"));
        assert_eq!(newer("2.1.354", "2.1.354"), None);
        assert_eq!(newer("2.1.354", "2.1.353"), None);
        assert_eq!(newer("", "2.1.354"), None);
        assert_eq!(newer("2.1.353", ""), None);
        assert_eq!(newer("2.1.353", "claude"), None);

        let home = tempfile::tempdir().unwrap();
        let versions = home.path().join(".local/share/claude/versions");
        let bundle = versions.join("bundles/2.1.354@b8/claude.app/Contents/MacOS");
        std::fs::create_dir_all(&bundle).unwrap();
        std::fs::create_dir_all(home.path().join(".local/bin")).unwrap();
        std::fs::write(bundle.join("claude"), "").unwrap();
        std::os::unix::fs::symlink(bundle.join("claude"), versions.join("2.1.354")).unwrap();
        std::os::unix::fs::symlink(
            versions.join("2.1.354"),
            home.path().join(".local/bin/claude"),
        )
        .unwrap();
        assert_eq!(installed(home.path()), some("2.1.354"));
    }

    const TABLE: &str = "100 1 S ?? /Applications/Varp.app/Contents/MacOS/stable
        200 100 Ss ttys001 -zsh
        210 200 S+ ttys001 claude
        400 100 Ss ttys003 -zsh
        410 400 S+ ttys003 mosh-client
        920 1 S+ ttys011 claude
        940 1 S+ ttys012 claude";

    fn found(look: &Look, shell: u32, rows: &[String]) -> Option<String> {
        resolve(look, Some(shell), &Seen::on("", rows)).map(|record| record.session)
    }

    #[test]
    fn the_border_of_the_prompt_names_the_session() {
        assert_eq!(
            name_in_border("──────────────────────────── HFUSION ─"),
            Some("HFUSION")
        );
        assert_eq!(
            name_in_border("  ─────────── my session ──  "),
            Some("my session")
        );
        assert_eq!(
            name_in_border("─────────────────────────────────────"),
            None
        );
        // Fast mode puts its mark before the name.
        assert_eq!(
            name_in_border("──────────────────── ↯  OAKS ─"),
            Some("OAKS")
        );
        assert_eq!(
            name_in_border("──────── ↯  my session ─"),
            Some("my session")
        );
        assert_eq!(name_in_border("──────── ↯ ─"), Some("↯"));
        assert_eq!(name_in_border("some text ─ more"), None);
        assert_eq!(name_in_border("❯ hello"), None);
    }

    #[test]
    fn the_name_is_found_in_rows_with_colours() {
        // Every cell with its own colour, as the app gives a screen's rows.
        let coloured: String = "──────────── HFUSION ─"
            .chars()
            .map(|c| format!("\u{1b}[38;5;244m{c}\u{1b}[0m"))
            .collect();
        let rows = vec![
            "\u{1b}[1m● Working\u{1b}[0m".to_owned(),
            coloured,
            "\u{1b}[39m❯\u{a0}".to_owned(),
            "\u{1b}[2m──────────────────────\u{1b}[0m".to_owned(),
            "  status \u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\ ".to_owned(),
        ];
        assert_eq!(name_on_screen(&rows).as_deref(), Some("HFUSION"));
        assert_eq!(name_on_screen(&rows[2..]), None);
        assert_eq!(plain(&rows[4]), "  status link ");
    }

    #[test]
    fn a_session_in_the_pane_itself() {
        let records = vec![record(210, "direct", "", ""), record(920, "other", "", "A")];
        let look = Look::written(TABLE, records);
        assert_eq!(found(&look, 200, &[]).as_deref(), Some("direct"));
    }

    #[test]
    fn a_session_that_started_others_is_the_one_shown() {
        let listing = "200 100 Ss ttys001 -zsh\n230 200 S+ ttys001 claude\n240 230 S+ ttys001 /bin/zsh\n\
                       215 240 S+ ttys001 claude\n216 240 S+ ttys001 claude\n217 230 S ?? claude";
        let mut helper = record(216, "helper", "", "A");
        helper.helper = true;
        // The inner ones first, as a folder may list them.
        let records = vec![
            helper,
            record(217, "in a step", "", "A"),
            record(215, "inner", "", ""),
            record(230, "outer", "", "A"),
        ];
        let look = Look::written(listing, records);
        assert_eq!(found(&look, 200, &[]).as_deref(), Some("outer"));
    }

    /// Control-Z is a key of Claude Code: what runs then in the same tab is what it shows.
    #[test]
    fn a_session_that_was_stopped_is_not_shown() {
        let listing =
            "200 100 Ss ttys001 -zsh\n210 200 T ttys001 claude\n220 200 S+ ttys001 claude";
        let records = vec![
            record(210, "stopped", "", "A"),
            record(220, "in front", "", "B"),
        ];
        let look = Look::written(listing, records);
        assert_eq!(found(&look, 200, &[]).as_deref(), Some("in front"));
        let look = Look::written(
            "200 100 Ss+ ttys001 -zsh\n210 200 T ttys001 claude",
            vec![record(210, "stopped", "", "A")],
        );
        assert_eq!(found(&look, 200, &[]), None);
    }

    #[test]
    fn the_folder_in_an_environment() {
        let folder = |line: &str| folder_in(line).map(|path| path.display().to_string());
        assert_eq!(
            folder(
                "claude --resume x HOME=/Users/a CLAUDE_CONFIG_DIR=/Users/a/My Claude/ TERM=xterm"
            ),
            Some("/Users/a/My Claude".to_owned())
        );
        assert_eq!(
            folder("claude CLAUDE_CONFIG_DIR=/tmp/c"),
            Some("/tmp/c".to_owned())
        );
        assert_eq!(folder("claude CLAUDE_CONFIG_DIR= TERM=x"), None);
        assert_eq!(folder("claude HOME=/Users/a"), None);
    }

    #[test]
    fn a_session_shown_from_further_away_is_found_by_its_name() {
        let two = |one: &str, other: &str| {
            vec![
                record(920, "first", "", one),
                record(940, "second", "", other),
            ]
        };
        let rows = [
            "some answer".to_owned(),
            "──────────────────── B ─".to_owned(),
            "❯ ".to_owned(),
        ];
        let look = Look::written(TABLE, two("A", "B"));
        assert_eq!(found(&look, 400, &rows).as_deref(), Some("second"));
        // Two running sessions with one name: no guess.
        assert_eq!(
            found(&Look::written(TABLE, two("B", "B")), 400, &rows),
            None
        );
        // One of them went on in the background: the other record is that one's.
        let mut moved = two("B", "B");
        moved[0].parked = Some("4371551c".to_owned());
        moved[1].job = Some("4371551c".to_owned());
        assert_eq!(
            found(&Look::written(TABLE, moved), 400, &rows).as_deref(),
            Some("second")
        );
        // A record whose process is gone does not count.
        let gone = Look::written(TABLE, vec![record(5555, "old", "", "B")]);
        assert_eq!(found(&gone, 400, &rows), None);
    }

    #[test]
    fn the_record_of_a_background_session() {
        let read = |text: &str| super::record(&serde_json::from_str(text).unwrap()).unwrap();
        let job =
            read(r#"{"pid":52,"sessionId":"s","kind":"bg","jobId":"4371551c","unwatched":true}"#);
        assert!(!job.helper && job.unwatched && job.is_live());
        assert_eq!(job.job.as_deref(), Some("4371551c"));
        assert!(
            !read(r#"{"pid":21,"sessionId":"s","kind":"interactive","parkedJobId":"4371551c"}"#)
                .is_live()
        );
        assert!(!read(r#"{"pid":60,"sessionId":"s","kind":"bg","spare":true}"#).is_live());
        assert!(read(r#"{"pid":61,"sessionId":"s","kind":"sdk"}"#).helper);
    }
}
