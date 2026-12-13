//! A Claude Code session that runs on another machine.
//!
//! A pane may show a session from far away: `ssh` or `mosh` runs in the pane,
//! and the session, its record and its file are on the machine at the other
//! end. `sessions` finds nothing for such a pane. This module asks the other
//! machine, over the same road the pane itself took:
//!
//! 1. The `ssh` or `mosh-client` process in the pane says where the pane is
//!    connected to (the destination and the ssh options it was started with).
//! 2. One `ssh` call there lists Claude Code's records of running sessions
//!    (`~/.claude/sessions/*.json`) and the running processes. The session is
//!    the one whose name is drawn in the border of the prompt on the screen.
//! 3. A second `ssh` call sends the end of that session's file and then every
//!    line that is added to it (`tail -f`), into a file in the temporary
//!    folder here. `transcript` and `chat` read that copy as they read a
//!    session file of this Mac. The copy and the `ssh` process go away with
//!    the [`Feed`].
//!
//! A file a client hands over for such a pane (see `files`) is passed on the
//! same way, into `~/.varp/uploads` on the other machine: that is where the
//! session can read it. It is the only thing written there.
//!
//! Nothing is installed on the other machine: it needs a POSIX shell, `ps`,
//! `tail`, `head`, `wc` and `find`. `ssh` runs in batch mode, so it only
//! works where the person can already log in without typing a password, and
//! never asks for one.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::sessions::{self, Processes, Record};
use super::transcript;

const SSH: &str = "/usr/bin/ssh";

/// How much of the end of the session file is sent first. Less than what
/// `transcript::history` reads, so that it reads all of the copy.
const HISTORY_BYTES: u64 = 5_500_000;

/// How long the list of sessions may take, and the first part of the file.
const LIST_TIMEOUT: Duration = Duration::from_secs(12);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(20);
/// How long passing a file on may take (64 MB at most).
const PUT_TIMEOUT: Duration = Duration::from_secs(180);

/// The line between the records and the process ids in the answer to [`LIST`].
const RUNNING: &str = "==running==";

/// Every record of a running session, one per line, then the ids of the
/// running processes. (No single quote in here: it is sent inside a pair.)
const LIST: &str = r#"for f in "$HOME"/.claude/sessions/*.json; do [ -f "$f" ] && cat "$f" && echo; done; echo ==running==; ps -axo pid="#;

/// Stores what comes in as the file `NAME` in `~/.varp/uploads` (under a free
/// name), removes files there that are older than 14 days, and prints the
/// size and the path of the new file.
const PUT: &str = r#"umask 077; d="$HOME/.varp/uploads"; mkdir -p "$d" && chmod 700 "$d" || exit 45; find "$d" -type f -mtime +14 -exec rm -f {} + 2>/dev/null; f="$d/NAME"; n=0; while [ -e "$f" ]; do n=$((n+1)); f="$d/$n-NAME"; done; cat > "$f" || exit 46; echo "$(wc -c < "$f" | tr -d " ") $f""#;

/// The road to the machine a pane is connected to: the arguments for `ssh`
/// up to and including the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Route(pub Vec<String>);

/// The copy of a far session's file, growing while this lives.
pub(super) struct Feed {
    child: Child,
    path: PathBuf,
}

impl Feed {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Where the pane whose shell is `shell` is connected to, if `ssh` or `mosh`
/// runs in it. `args_of` answers the command line of a process.
pub(super) fn route(
    shell: u32,
    processes: &Processes,
    args_of: impl Fn(u32) -> Option<String>,
) -> Option<Route> {
    let mut inside: Vec<u32> = sessions::descendants(shell, processes)
        .into_iter()
        .collect();
    inside.sort_unstable();
    let named = |wanted: &str| {
        inside.iter().copied().find(|pid| {
            processes.get(pid).is_some_and(|(_, command)| {
                Path::new(command)
                    .file_name()
                    .is_some_and(|name| name == wanted)
            })
        })
    };
    // mosh first: its own ssh is gone once the connection stands, and an ssh
    // next to it would be something else.
    if let Some(pid) = named("mosh-client") {
        return mosh_route(&args_of(pid)?);
    }
    ssh_route(&args_of(named("ssh")?)?)
}

/// The command line of a process, as `ps` shows it.
pub(super) fn args_of(pid: u32) -> Option<String> {
    let output = Command::new("/bin/ps")
        .args(["-ww", "-o", "args=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    let args = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!args.is_empty()).then_some(args)
}

/// `ssh` options that take a value.
const SSH_VALUE_FLAGS: &str = "BbcDEeFIiJLlmOoPpQRSWw";
/// Of those, the ones that say how to reach the machine. They are kept.
const SSH_ROAD_FLAGS: &str = "FiJlop";

fn destination(token: &str) -> Option<String> {
    let fits = !token.is_empty()
        && !token.starts_with('-')
        && token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._@:%[]-/".contains(c));
    fits.then(|| token.to_owned())
}

/// From the command line of `ssh [options] destination [command]`.
fn ssh_route(args: &str) -> Option<Route> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let (mut road, rest) = road_options(tokens.get(1..)?);
    let rest = match rest.first() {
        Some(&"--") => &rest[1..],
        _ => rest,
    };
    road.push(destination(rest.first()?)?);
    Some(Route(road))
}

/// Splits the tokens of an ssh command line after the program's name into
/// the options that are kept and the tokens from the destination on.
fn road_options<'a, 'b>(tokens: &'b [&'a str]) -> (Vec<String>, &'b [&'a str]) {
    let mut road = Vec::new();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        // ssh has no long options: `--` ends its options, and `--name` is the
        // next option of mosh.
        if token.starts_with("--") {
            break;
        }
        let Some(flags) = token.strip_prefix('-') else {
            break;
        };
        at += 1;
        // A cluster like `-tt` or `-Ap 22`: flags without a value, at most one
        // with a value at its end, which takes the rest or the next token.
        for (index, flag) in flags.char_indices() {
            if !SSH_VALUE_FLAGS.contains(flag) {
                continue;
            }
            let inline = &flags[index + flag.len_utf8()..];
            let value = if inline.is_empty() {
                let value = tokens.get(at).copied();
                at += 1;
                value
            } else {
                Some(inline)
            };
            if let Some(value) = value {
                // The pane's own shared connection (`ControlMaster`,
                // `ControlPath`, `ControlPersist`) is left alone: a call from
                // here makes its own.
                let shared = flag == 'o'
                    && value
                        .get(..7)
                        .is_some_and(|start| start.eq_ignore_ascii_case("control"));
                if SSH_ROAD_FLAGS.contains(flag) && !shared {
                    road.push(format!("-{flag}"));
                    road.push(value.to_owned());
                }
            }
            break;
        }
    }
    (road, tokens.get(at..).unwrap_or_default())
}

/// From the command line of `mosh-client`. mosh starts it as
/// `mosh-client -# <what mosh was called with> | <address> <port>`.
fn mosh_route(args: &str) -> Option<Route> {
    let tokens: Vec<&str> = args.split_whitespace().collect();
    let start = tokens.iter().position(|token| *token == "-#")? + 1;
    let end = tokens
        .iter()
        .rposition(|token| *token == "|")
        .filter(|end| *end >= start)?;
    let tokens = &tokens[start..end];
    let mut road = Vec::new();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        at += 1;
        if *token == "--" {
            return None; // the command began and no destination came before it
        }
        if token.starts_with("--ssh=") {
            // `--ssh=ssh -o X -p N`: the words of the ssh command follow, up
            // to mosh's next option or the destination.
            let (kept, rest) = road_options(&tokens[at..]);
            at = tokens.len() - rest.len();
            road.extend(kept);
            continue;
        }
        if *token == "-p" {
            at += 1; // mosh's own port
            continue;
        }
        if token.starts_with('-') {
            continue;
        }
        road.push(destination(token)?);
        return Some(Route(road));
    }
    None
}

fn ssh(route: &Route, script: &str) -> Command {
    debug_assert!(!script.contains('\''));
    let mut command = Command::new(SSH);
    command
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=6",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-o",
            "ClearAllForwardings=yes",
        ])
        .args(&route.0)
        .arg(format!("exec /bin/sh -c '{script}'"))
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn temporary_file(kind: &str) -> std::io::Result<(File, PathBuf)> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "varp-far-{kind}-{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    Ok((options.open(&path)?, path))
}

/// The session ids of the running sessions on the far machine that carry
/// `name`, from the answer to [`LIST`].
fn named_sessions(listing: &str, name: &str) -> Vec<String> {
    let (records, running) = listing.split_once(RUNNING).unwrap_or((listing, ""));
    let running: HashSet<u32> = running
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    records
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| sessions::record(&value))
        .filter(|record: &Record| record.name == name && running.contains(&record.pid))
        .map(|record| record.session)
        .collect()
}

/// The id of the one running session called `name` on the far machine. `None`
/// when the machine does not answer, or has no such session or several.
pub(super) fn session(route: &Route, name: &str) -> Option<String> {
    let listing = printed(ssh(route, LIST), LIST_TIMEOUT)?;
    let mut found = named_sessions(&listing, name).into_iter();
    match (found.next(), found.next()) {
        (Some(id), None) if transcript::valid_id(&id) => Some(id),
        _ => None,
    }
}

/// What a call prints. `None` when it fails or takes longer than `timeout`.
fn printed(mut command: Command, timeout: Duration) -> Option<String> {
    let (file, path) = temporary_file("out").ok()?;
    let printed = (|| {
        let mut child = command.stdout(file).spawn().ok()?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(40));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        std::fs::read_to_string(&path).ok()
    })();
    let _ = std::fs::remove_file(&path);
    printed
}

fn put_script(name: &str) -> Option<String> {
    let fits = !name.is_empty()
        && !name.starts_with(['.', '-'])
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    fits.then(|| PUT.replace("NAME", name))
}

/// The path in the answer to [`PUT`], when the whole file arrived.
fn put_path(answer: &str, bytes: u64) -> Option<String> {
    let (stored, path) = answer.trim_end_matches(['\r', '\n']).split_once(' ')?;
    (stored.parse() == Ok(bytes) && path.starts_with('/') && !path.contains('\n'))
        .then(|| path.to_owned())
}

/// Passes the file at `path` on to the far machine, under its own name, and
/// answers its path there. `None` when that did not work; nothing is left
/// half-done here, and at most an unfinished file there.
pub(super) fn put(route: &Route, path: &Path) -> Option<String> {
    let script = put_script(path.file_name()?.to_str()?)?;
    let file = File::open(path).ok()?;
    let bytes = file.metadata().ok()?.len();
    let mut command = ssh(route, &script);
    command.stdin(file);
    put_path(&printed(command, PUT_TIMEOUT)?, bytes)
}

/// Sends, for the session `id`: the number of bytes of history that follow
/// (a line of its own), that history from the start of a line on, and then
/// every byte the file grows by. Ends with status 44 when the session has no
/// file there.
fn feed_script(id: &str) -> String {
    format!(
        r#"f=$(ls -t "$HOME"/.claude/projects/*/{id}.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; s=$(wc -c < "$f" | tr -d " "); start=1; if [ "$s" -gt {HISTORY_BYTES} ]; then l=$(tail -c {HISTORY_BYTES} "$f" | head -n 1 | wc -c | tr -d " "); start=$((s - {HISTORY_BYTES} + l + 1)); fi; echo $((s - start + 1)); exec tail -c +$start -f "$f""#
    )
}

/// How many bytes the copy holds once the history is in: the first line says
/// how many follow it. `None` while that line is not there yet.
fn history_end(path: &Path) -> Option<u64> {
    let mut start = [0u8; 32];
    let count = File::open(path).ok()?.read(&mut start).ok()?;
    let line = start[..count].iter().position(|byte| *byte == b'\n')?;
    let bytes: u64 = std::str::from_utf8(&start[..line]).ok()?.parse().ok()?;
    Some(line as u64 + 1 + bytes)
}

/// Starts the copy of the far session's file and waits until its history is
/// here. `None` when the machine does not answer or has no file for it.
pub(super) fn feed(route: &Route, id: &str) -> Option<Feed> {
    if !transcript::valid_id(id) {
        return None;
    }
    let (file, path) = temporary_file("feed").ok()?;
    let child = match ssh(route, &feed_script(id)).stdout(file).spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            return None;
        }
    };
    let mut feed = Feed { child, path };
    let deadline = Instant::now() + HISTORY_TIMEOUT;
    loop {
        let size = std::fs::metadata(&feed.path).map_or(0, |meta| meta.len());
        match history_end(&feed.path) {
            Some(end) if size >= end => return Some(feed),
            // Slow, but coming: what is still missing arrives as new lines.
            Some(_) if Instant::now() >= deadline => return Some(feed),
            _ => {}
        }
        // The call ended (no such file, no connection) or nothing came.
        if !matches!(feed.child.try_wait(), Ok(None)) || Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route_of(words: &[&str]) -> Option<Route> {
        Some(Route(words.iter().map(|word| (*word).to_owned()).collect()))
    }

    #[test]
    fn where_a_mosh_client_is_connected_to() {
        assert_eq!(
            mosh_route(
                "/opt/homebrew/Cellar/mosh/1.4.0_43/bin/mosh-client -# --ssh=ssh -o HostName=100.64.0.7 --predict=always --server=/opt/homebrew/bin/mosh-server me@mini -- /opt/homebrew/bin/tmux attach -d -t WORK | 100.64.0.7 60020"
            ),
            route_of(&["-o", "HostName=100.64.0.7", "me@mini"])
        );
        assert_eq!(
            mosh_route("mosh-client -# mini | 192.168.1.5 60001"),
            route_of(&["mini"])
        );
        assert_eq!(
            mosh_route(
                "mosh-client -# -p 60005 --ssh=ssh -p 2222 -i /keys/k me@mini | 10.0.0.2 60005"
            ),
            route_of(&["-p", "2222", "-i", "/keys/k", "me@mini"])
        );
        // Not started by mosh, or nothing to go by.
        assert_eq!(mosh_route("mosh-client 10.0.0.2 60001"), None);
        assert_eq!(mosh_route("mosh-client -# -- top | 10.0.0.2 60001"), None);
    }

    #[test]
    fn where_an_ssh_is_connected_to() {
        assert_eq!(ssh_route("ssh mini"), route_of(&["mini"]));
        assert_eq!(
            ssh_route(
                "/usr/bin/ssh -tt -A -p 2222 -L 8080:localhost:80 -oHostName=10.0.0.2 -J jump me@mini tmux attach"
            ),
            route_of(&[
                "-p",
                "2222",
                "-o",
                "HostName=10.0.0.2",
                "-J",
                "jump",
                "me@mini"
            ])
        );
        assert_eq!(
            ssh_route("ssh -Ap2222 me@mini"),
            route_of(&["-p", "2222", "me@mini"])
        );
        // As the app itself starts ssh in a pane.
        assert_eq!(
            ssh_route(
                "ssh -o ControlMaster=yes -o ControlPath=~/.ssh/1178556 -t -o HostName=mini.example.net me@mini \nexport TERM_PROGRAM='WarpTerminal'"
            ),
            route_of(&["-o", "HostName=mini.example.net", "me@mini"])
        );
        assert_eq!(ssh_route("ssh"), None);
        assert_eq!(ssh_route("ssh -p"), None);
        // A destination that is no host name is not passed on.
        assert_eq!(ssh_route("ssh $(evil)"), None);
        assert_eq!(
            ssh_route("ssh -p 22 -- mini"),
            route_of(&["-p", "22", "mini"])
        );
    }

    #[test]
    fn the_process_in_the_pane_gives_the_route() {
        let processes = sessions::parse_processes(
            "  200   100 -zsh\n  210   200 /opt/homebrew/bin/mosh-client\n  300   100 -zsh\n  310   300 /usr/bin/ssh\n  400   100 -zsh\n  410   400 vim\n",
        );
        let args = |pid: u32| match pid {
            210 => Some("mosh-client -# me@mini -- tmux attach | 10.0.0.2 60001".to_owned()),
            310 => Some("ssh -p 2222 other".to_owned()),
            _ => None,
        };
        assert_eq!(route(200, &processes, args), route_of(&["me@mini"]));
        assert_eq!(
            route(300, &processes, args),
            route_of(&["-p", "2222", "other"])
        );
        assert_eq!(route(400, &processes, args), None);
    }

    #[test]
    fn the_far_session_is_the_running_one_with_the_name() {
        let listing = "{\"pid\":10,\"sessionId\":\"0cf8fd38-3e6b-49d2-a58f-d901af602c29\",\"name\":\"WORK\"}\n\
                       {\"pid\":11,\"sessionId\":\"1cf8fd38-3e6b-49d2-a58f-d901af602c29\",\"name\":\"WORK\"}\n\
                       {\"pid\":12,\"sessionId\":\"2cf8fd38-3e6b-49d2-a58f-d901af602c29\",\"name\":\"OTHER\"}\n\
                       not a record\n==running==\n    1\n   10\n   12\n";
        assert_eq!(
            named_sessions(listing, "WORK"),
            ["0cf8fd38-3e6b-49d2-a58f-d901af602c29"]
        );
        assert!(named_sessions(listing, "GONE").is_empty());
        assert!(named_sessions("", "WORK").is_empty());
    }

    /// The script that stores a file, run by this machine's own shell.
    #[test]
    fn a_file_is_stored_under_a_free_name() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = std::env::temp_dir().join(format!("varp-far-put-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let source = home.join("source");
        std::fs::write(&source, b"a picture").unwrap();
        let store = || {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", &put_script("20261212-photo.jpg").unwrap()])
                .env("HOME", &home)
                .stdin(File::open(&source).unwrap())
                .stderr(Stdio::null());
            put_path(&printed(command, Duration::from_secs(10)).unwrap(), 9).unwrap()
        };
        let uploads = home.join(".varp").join("uploads");
        let first = store();
        assert_eq!(Path::new(&first), uploads.join("20261212-photo.jpg"));
        assert_eq!(std::fs::read(&first).unwrap(), b"a picture");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(Path::new(&first)), 0o600);
        assert_eq!(mode(&uploads), 0o700);
        assert_eq!(Path::new(&store()), uploads.join("1-20261212-photo.jpg"));
        let _ = std::fs::remove_dir_all(&home);

        // A name that could leave the folder or end the script is not sent.
        assert_eq!(put_script("../x"), None);
        assert_eq!(put_script("a b"), None);
        assert_eq!(put_script("x';id;'"), None);
        assert_eq!(put_script(".hidden"), None);
        // Fewer bytes arrived than were sent, or no path came back.
        assert_eq!(put_path("5 /home/me/.varp/uploads/x\n", 9), None);
        assert_eq!(put_path("9 relative", 9), None);
        assert_eq!(put_path("", 0), None);
    }

    #[test]
    fn the_scripts_fit_between_single_quotes() {
        assert!(!LIST.contains('\''));
        assert!(!put_script("a.jpg").unwrap().contains('\''));
        assert!(!feed_script("0cf8fd38-3e6b-49d2-a58f-d901af602c29").contains('\''));
    }

    /// The scripts themselves, run by this machine's own shell on a session
    /// file made for the test: the history starts at a line, its length is
    /// announced, and what is added later follows.
    #[test]
    fn the_feed_sends_the_history_and_what_follows() {
        use std::io::Write as _;

        let home = std::env::temp_dir().join(format!("varp-far-test-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let id = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let file = project.join(format!("{id}.jsonl"));
        let line = format!("{{\"n\":\"{}\"}}\n", "x".repeat(1_000_000));
        let mut written = std::fs::File::create(&file).unwrap();
        for _ in 0..7 {
            written.write_all(line.as_bytes()).unwrap();
        }
        written.flush().unwrap();

        let (out, path) = temporary_file("test").unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &feed_script(id)])
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(out)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let end = loop {
            if let Some(end) = history_end(&path) {
                if std::fs::metadata(&path).unwrap().len() >= end {
                    break end;
                }
            }
            assert!(Instant::now() < deadline, "the history did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        };
        // Five whole lines fit into the history.
        let header = format!("{}\n", 5 * line.len());
        assert_eq!(end, (header.len() + 5 * line.len()) as u64);

        written.write_all(b"{\"n\":\"new\"}\n").unwrap();
        written.flush().unwrap();
        while std::fs::metadata(&path).unwrap().len() < end + 12 {
            assert!(Instant::now() < deadline, "the new line did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        let copy = std::fs::read(&path).unwrap();
        assert!(copy.starts_with(format!("{header}{{\"n\":\"x").as_bytes()));
        assert!(copy.ends_with(b"x\"}\n{\"n\":\"new\"}\n"));

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&home);
    }
}
