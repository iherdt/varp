//! Finds the Claude Code session that runs in a pane.
//!
//! Everything used here is Claude Code's own or the system's: nothing has to
//! be set up for it. Claude Code keeps one small record for every running
//! session in `~/.claude/sessions/<pid>.json` (its process id, its session id,
//! where it sits in tmux, the name it shows). A pane leads to one of them in
//! three ways, tried in this order:
//!
//! 1. The session's process runs in the pane: it descends from the pane's shell.
//! 2. A tmux client runs in the pane: tmux says which window and pane that
//!    client shows, and the record of the session there says the same.
//! 3. The pane shows the session from further away (mosh or ssh to this same
//!    Mac): Claude Code draws the session's name into the border of its
//!    prompt, and exactly one running session has that name.
//!
//! A session on another machine has no record here and is not found; `far`
//! asks that machine.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use serde_json::Value;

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
        helper: value["kind"]
            .as_str()
            .is_some_and(|kind| kind != "interactive"),
        config: None,
        version: value["version"].as_str().unwrap_or_default().to_owned(),
        update: None,
    })
}

pub(super) fn processes() -> Processes {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axo", "pid=,ppid=,comm="])
        .output()
    else {
        return Processes::new();
    };
    parse_processes(&String::from_utf8_lossy(&output.stdout))
}

pub(super) fn parse_processes(listing: &str) -> Processes {
    listing
        .lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, rest) = line.split_once(char::is_whitespace)?;
            let (parent, command) = rest.trim_start().split_once(char::is_whitespace)?;
            Some((
                pid.parse().ok()?,
                (parent.parse().ok()?, command.trim().to_owned()),
            ))
        })
        .collect()
}

pub(super) fn descendants(root: u32, processes: &Processes) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, (parent, _)) in processes {
        children.entry(*parent).or_default().push(*pid);
    }
    let mut found = HashSet::new();
    let mut queue = vec![root];
    while let Some(pid) = queue.pop() {
        for child in children.get(&pid).map(Vec::as_slice).unwrap_or_default() {
            if found.insert(*child) {
                queue.push(*child);
            }
        }
    }
    found
}

/// How many steps `pid` is below `root`.
pub(super) fn depth(pid: u32, root: u32, processes: &Processes) -> usize {
    let mut at = pid;
    let mut steps = 0;
    while at != root && steps < processes.len() {
        let Some((parent, _)) = processes.get(&at) else {
            break;
        };
        at = *parent;
        steps += 1;
    }
    steps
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

/// The session id for a pane whose shell is `shell` and whose screen shows
/// `rows`. `tmux_location` answers where a tmux client (by pid) is looking.
pub(super) fn resolve(
    shell: Option<u32>,
    rows: &[String],
    records: &[Record],
    processes: &Processes,
    tmux_location: impl Fn(u32, &str) -> Option<String>,
) -> Option<String> {
    resolve_record(shell, rows, records, processes, tmux_location).map(|record| record.session)
}

/// As [`resolve`], with the whole record of the session.
pub(super) fn resolve_record(
    shell: Option<u32>,
    rows: &[String],
    records: &[Record],
    processes: &Processes,
    tmux_location: impl Fn(u32, &str) -> Option<String>,
) -> Option<Record> {
    let live: Vec<&Record> = records
        .iter()
        .filter(|record| processes.contains_key(&record.pid))
        .collect();
    if let Some(shell) = shell {
        let inside = descendants(shell, processes);
        // A session may have started others (`claude -p` in a step of its
        // own): the pane shows the one a person types into, the outermost.
        if let Some(record) = live
            .iter()
            .filter(|record| inside.contains(&record.pid))
            .min_by_key(|record| (record.helper, depth(record.pid, shell, processes)))
        {
            return Some((*record).clone());
        }
        for pid in &inside {
            let Some((_, command)) = processes.get(pid) else {
                continue;
            };
            if Path::new(command)
                .file_name()
                .is_none_or(|name| name != "tmux")
            {
                continue;
            }
            let Some(location) = tmux_location(*pid, command) else {
                continue;
            };
            if let Some(record) = live
                .iter()
                .filter(|record| record.tmux == location)
                .min_by_key(|record| (record.helper, depth(record.pid, 1, processes)))
            {
                return Some((*record).clone());
            }
        }
    }
    let name = name_on_screen(rows)?;
    let mut named = live
        .iter()
        .filter(|record| record.name == name && !record.helper);
    match (named.next(), named.next()) {
        (Some(record), None) => Some((*record).clone()),
        _ => None,
    }
}

/// Asks tmux which window and pane the client `pid` shows, in the form Claude
/// Code's records use. `command` is what the client was started from.
pub(super) fn tmux_location(pid: u32, command: &str) -> Option<String> {
    TmuxClients::default().location(pid, command)
}

/// A tmux server: the program to ask and the options that lead to the server.
pub(super) type TmuxServer = (PathBuf, Vec<String>);

/// The tmux servers that run, as far as the processes tell: every `tmux`
/// process, a client or a server, was started with what leads to its server.
pub(super) fn tmux_servers(processes: &Processes) -> Vec<TmuxServer> {
    let mut lines = None;
    let mut found: Vec<TmuxServer> = Vec::new();
    for (pid, (_, command)) in processes {
        if Path::new(command)
            .file_name()
            .is_none_or(|name| name != "tmux")
        {
            continue;
        }
        let Some(tmux) = tmux_binary(command) else {
            continue;
        };
        let Some(line) = lines.get_or_insert_with(command_lines).get(pid) else {
            continue;
        };
        let server = (tmux, server_args(line));
        if !found.contains(&server) {
            found.push(server);
        }
    }
    found
}

/// What a tmux server prints for a command. `None` when it does not answer.
pub(super) fn ask_tmux((tmux, server): &TmuxServer, command: &[&str]) -> Option<String> {
    let output = Command::new(tmux)
        .args(server)
        .args(command)
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Whether `pid` runs below a tmux server: in a pane of tmux.
pub(super) fn under_tmux(pid: u32, processes: &Processes) -> bool {
    let mut at = pid;
    for _ in 0..processes.len() {
        let Some((parent, _)) = processes.get(&at) else {
            return false;
        };
        at = *parent;
        if is_named(at, &["tmux"], processes) {
            return true;
        }
    }
    false
}

/// Whether `pid` is `root` or runs below it.
pub(super) fn below(pid: u32, root: u32, processes: &Processes) -> bool {
    let mut at = pid;
    for _ in 0..=processes.len() {
        if at == root {
            return true;
        }
        let Some((parent, _)) = processes.get(&at) else {
            return false;
        };
        at = *parent;
    }
    false
}

/// As [`tmux_location`], for many panes in one look: every tmux server is
/// asked once, and so is the system for the clients' command lines.
#[derive(Default)]
pub(super) struct TmuxClients {
    command_lines: OnceCell<HashMap<u32, String>>,
    listings: RefCell<Vec<(TmuxServer, Option<String>)>>,
}

/// The tmux pane a client shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TmuxPane {
    /// `session:@window.%pane`.
    pub location: String,
    /// The program the pane was started with.
    pub pid: Option<u32>,
    /// The title the program in it gave.
    pub title: String,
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

/// When a process was started, in milliseconds since 1970.
pub(super) fn started(pid: u32) -> Option<u64> {
    let system = look_at(pid, sysinfo::ProcessRefreshKind::nothing());
    Some(system.process(sysinfo::Pid::from_u32(pid))?.start_time() * 1000)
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

/// Looks for something below the shell of a pane or, when nothing is there,
/// below what a tmux client in the pane shows; the second part says which
/// tmux pane that was.
pub(super) fn in_pane<T>(
    shell: u32,
    processes: &Processes,
    tmux: impl Fn(u32, &str) -> Option<TmuxPane>,
    look: impl Fn(u32) -> Option<T>,
) -> Option<(T, Option<TmuxPane>)> {
    if let Some(found) = look(shell) {
        return Some((found, None));
    }
    descendants(shell, processes).into_iter().find_map(|pid| {
        let (_, command) = processes.get(&pid)?;
        if Path::new(command).file_name()? != "tmux" {
            return None;
        }
        let pane = tmux(pid, command)?;
        Some((look(pane.pid?)?, Some(pane)))
    })
}

/// Whether the process is, by its name, one of `names`.
pub(super) fn is_named(pid: u32, names: &[&str], processes: &Processes) -> bool {
    processes
        .get(&pid)
        .and_then(|(_, command)| Path::new(command).file_name()?.to_str())
        .is_some_and(|file| names.contains(&file))
}

impl TmuxClients {
    pub(super) fn location(&self, pid: u32, command: &str) -> Option<String> {
        Some(self.pane(pid, command)?.location)
    }

    pub(super) fn pane(&self, pid: u32, command: &str) -> Option<TmuxPane> {
        let tmux = tmux_binary(command)?;
        // The client's own -L or -S says which tmux server it talks to.
        let args = self.command_lines.get_or_init(command_lines).get(&pid)?;
        let server = (tmux, server_args(args));
        let mut listings = self.listings.borrow_mut();
        let at = match listings.iter().position(|(known, _)| *known == server) {
            Some(at) => at,
            None => {
                let listing = list_clients(&server);
                listings.push((server, listing));
                listings.len() - 1
            }
        };
        client_pane(listings[at].1.as_deref()?, pid)
    }
}

/// Every process's command line.
fn command_lines() -> HashMap<u32, String> {
    let Ok(output) = Command::new("/bin/ps")
        .args(["-axwwo", "pid=,args="])
        .output()
    else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (pid, args) = line.trim_start().split_once(char::is_whitespace)?;
            Some((pid.parse().ok()?, args.trim().to_owned()))
        })
        .collect()
}

fn list_clients((tmux, args): &TmuxServer) -> Option<String> {
    let output = Command::new(tmux)
        .args(args)
        .args([
            "list-clients",
            "-F",
            "#{client_pid}\t#{session_name}:#{window_id}.#{pane_id}\t#{pane_pid}\t#{pane_title}",
        ])
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Where the client `pid` is in what [`list_clients`] answered.
fn client_pane(listing: &str, pid: u32) -> Option<TmuxPane> {
    listing.lines().find_map(|line| {
        let mut parts = line.splitn(4, '\t');
        if parts.next()?.trim().parse() != Ok(pid) {
            return None;
        }
        Some(TmuxPane {
            location: parts.next()?.trim().to_owned(),
            pid: parts.next().and_then(|pid| pid.trim().parse().ok()),
            title: parts.next().unwrap_or_default().trim().to_owned(),
        })
    })
}

fn tmux_binary(command: &str) -> Option<PathBuf> {
    let given = Path::new(command);
    if given.is_absolute() {
        return Some(given.to_owned());
    }
    // Started by name: where package managers and the system put it.
    [
        "/opt/homebrew/bin/tmux",
        "/usr/local/bin/tmux",
        "/opt/local/bin/tmux",
        "/usr/bin/tmux",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|path| path.is_file())
}

/// `-L name` or `-S path` (also written `-Lname`, `-Spath`) from a tmux command line.
fn server_args(command_line: &str) -> Vec<String> {
    let words: Vec<&str> = command_line.split_whitespace().skip(1).collect();
    let mut index = 0;
    while index < words.len() {
        let word = words[index];
        if !word.starts_with('-') {
            break; // the tmux command (attach, new-session): its options are not ours
        }
        for flag in ["-L", "-S"] {
            if word == flag {
                return words
                    .get(index + 1)
                    .map(|value| vec![flag.to_owned(), (*value).to_owned()])
                    .unwrap_or_default();
            }
            if let Some(value) = word.strip_prefix(flag) {
                return vec![flag.to_owned(), value.to_owned()];
            }
        }
        // -f takes a value; the other options before the command take none.
        index += if matches!(word, "-f" | "-c" | "-T") {
            2
        } else {
            1
        };
    }
    Vec::new()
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
        }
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

    fn table() -> Processes {
        parse_processes(
            "  100     1 /Applications/Warp.app/Contents/MacOS/stable\n  200   100 -zsh\n  210   200 claude\n  300   100 -zsh\n  310   300 /opt/homebrew/bin/tmux\n  400   100 -zsh\n  410   400 mosh-client\n  900     1 /opt/homebrew/bin/tmux\n  910   900 -zsh\n  920   910 claude\n  930   900 -zsh\n  940   930 claude\n",
        )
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
            name_in_border("──────────────────── ↯  LCCS ─"),
            Some("LCCS")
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
        let records = [
            record(210, "direct", "", ""),
            record(920, "other", "A:@1.%1", "A"),
        ];
        let found = resolve(Some(200), &[], &records, &table(), |_, _| None);
        assert_eq!(found.as_deref(), Some("direct"));
    }

    #[test]
    fn a_session_that_started_others_is_the_one_shown() {
        let processes = parse_processes(
            " 100 1 stable\n 200 100 -zsh\n 230 200 claude\n 240 230 /bin/zsh\n 215 240 claude\n 216 240 claude\n",
        );
        let mut helper = record(216, "helper", "A:@1.%1", "A");
        helper.helper = true;
        // The inner ones first, as a folder may list them.
        let records = [
            helper,
            record(215, "inner", "A:@1.%1", ""),
            record(230, "outer", "A:@1.%1", "A"),
        ];
        let found = resolve(Some(200), &[], &records, &processes, |_, _| None);
        assert_eq!(found.as_deref(), Some("outer"));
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
    fn a_session_behind_a_tmux_client() {
        let records = [
            record(920, "first", "A:@1.%1", "A"),
            record(940, "second", "B:@2.%2", "B"),
        ];
        let found = resolve(Some(300), &[], &records, &table(), |pid, command| {
            assert_eq!((pid, command), (310, "/opt/homebrew/bin/tmux"));
            Some("B:@2.%2".to_owned())
        });
        assert_eq!(found.as_deref(), Some("second"));
    }

    #[test]
    fn a_session_shown_from_further_away_is_found_by_its_name() {
        let records = [
            record(920, "first", "A:@1.%1", "A"),
            record(940, "second", "B:@2.%2", "B"),
        ];
        let rows = [
            "some answer".to_owned(),
            "──────────────────── B ─".to_owned(),
            "❯ ".to_owned(),
        ];
        let found = resolve(Some(400), &rows, &records, &table(), |_, _| None);
        assert_eq!(found.as_deref(), Some("second"));
        // Two running sessions with one name: no guess.
        let twins = [
            record(920, "first", "", "B"),
            record(940, "second", "", "B"),
        ];
        assert_eq!(
            resolve(Some(400), &rows, &twins, &table(), |_, _| None),
            None
        );
        // A record whose process is gone does not count.
        let gone = [record(5555, "old", "", "B")];
        assert_eq!(
            resolve(Some(400), &rows, &gone, &table(), |_, _| None),
            None
        );
    }

    #[test]
    fn a_client_is_found_in_the_listing() {
        let listing = "310\tB:@2.%2\t77\tone\n311\tA:@1.%1\t78\tFix it | shop\n";
        assert_eq!(
            client_pane(listing, 311),
            Some(TmuxPane {
                location: "A:@1.%1".to_owned(),
                pid: Some(78),
                title: "Fix it | shop".to_owned(),
            })
        );
        assert_eq!(client_pane(listing, 31), None);
    }

    #[test]
    fn the_tmux_server_a_client_talks_to() {
        assert_eq!(server_args("tmux -L work attach -t x"), ["-L", "work"]);
        assert_eq!(
            server_args("/opt/homebrew/bin/tmux -S/tmp/sock new -s x"),
            ["-S", "/tmp/sock"]
        );
        assert_eq!(
            server_args("tmux -u -f /dev/null -L zz attach"),
            ["-L", "zz"]
        );
        assert!(server_args("tmux attach -t -L").is_empty());
        assert!(server_args("tmux new-session -A -s NAME").is_empty());
    }
}
