//! A Claude Code session that runs on another machine.
//!
//! A pane may show a session from far away: `ssh` or `mosh` runs in the pane,
//! and the session, its record and its file are on the machine at the other
//! end. `sessions` finds nothing for such a pane. This module asks the other
//! machine, over the same road the pane itself took:
//!
//! 1. The `ssh` or `mosh-client` process in the pane says where the pane is
//!    connected to (the destination and the ssh options it was started with).
//! 2. One `ssh` call there does the rest, so that the other machine is logged
//!    in to once. It first lists Claude Code's records of running sessions
//!    (`~/.claude/sessions/*.json`) and the running processes. The session is
//!    the one whose name is drawn in the border of the prompt on the screen;
//!    its id is sent back to the same call.
//! 3. The call then sends the end of that session's file and after it every
//!    line that is added (`tail -f`), into a file in the temporary folder
//!    here. `transcript` and `chat` read that copy as they read a session
//!    file of this Mac. The copy and the `ssh` process go away with the
//!    [`Feed`]. The end of the file is sent without the pictures (but for
//!    their start) and other encoded data in it, which nothing here reads and
//!    which are most of its bytes, and the connection is compressed: a conversation opens in the
//!    time of a few hundred kilobytes, not of several megabytes.
//!
//! Logging in is what takes longest then, so the connection such a call makes
//! is kept for some minutes (ssh's own connection sharing, with its socket in
//! `~/.varp/far`): the next conversation on the same machine opens over it
//! without logging in again. A kept connection that does not answer is given
//! up and the call is made afresh.
//!
//! A file a client hands over for such a pane (see `files`) is passed on the
//! same way, into `~/.varp/uploads` on the other machine: that is where the
//! session can read it. It is the only thing written there.
//!
//! Nothing is installed on the other machine: it needs a POSIX shell, `ps`,
//! `tail`, `head`, `wc`, `grep` and `find`, and to leave the encoded data out
//! `perl` or a `sed` that knows `-E` (without either it is sent along). `ssh` runs in batch mode, so it only
//! works where the person can already log in without typing a password, and
//! never asks for one.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::sessions::{self, Processes, Record};
use super::transcript;

const SSH: &str = "/usr/bin/ssh";

/// How much of the end of the session file is looked at first. Less than what
/// `transcript::history` reads, so that it reads all of the copy.
const HISTORY_BYTES: u64 = 5_500_000;

/// The line that follows the history in the copy of a far session's file (see
/// [`FEED`]), with the end of the line before it.
const HISTORY_END: &[u8] = b"\n{\"varp\":\"history\"}\n";

/// One call for a far session's conversation. It answers [`LIST`] and the line
/// [`LISTED`] where errors go, and waits for the id of the session that is
/// wanted, on a line. For that session it then sends the end of its file from
/// the start of a line on, out of at most `@LIMIT@` bytes of the file: the
/// records that have a `uuid` (the conversation; the others are bookkeeping
/// that `transcript` passes over), without the long runs of encoded data in
/// them (pictures, signatures; `perl` does that ten times faster than `sed`,
/// so it is used where there is one). Of a PNG or JPEG the start stays, which
/// says how large it is (see `pictures::sizes`). Where there is a `perl`, every one of
/// these lines has its place in the file in front of it, as a number and a
/// tab, and a line `{"varp":"start"}` with the place the look began at comes
/// first: with that, the part before can be asked for later ([`PAGE`]).
/// Then an empty line and the
/// line [`HISTORY_END`]; then every byte the file grows by, as it is. A line
/// that is being written at that moment is waited for, for a second at most.
/// Ends with status 43 when no id comes and 44 when the session has no file
/// there. (No single quote in here: it is sent inside a pair.)
const FEED: &str = r#"bare() { if command -v perl >/dev/null 2>&1; then perl -pe "s/[A-Za-z0-9+\/=]{200,}//g"; elif echo aaa | sed -E "s/a{2,}//" >/dev/null 2>&1; then LC_ALL=C sed -E "s/[A-Za-z0-9+\/=]{200,}//g"; else cat; fi; }; { @LIST@; echo; echo ==listed==; } >&2; read id || exit 43; [ -n "$id" ] || exit 43; f=$(ls -t "$HOME"/.claude/projects/*/"$id".jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; s=$(wc -c < "$f" | tr -d " "); i=0; while [ "$s" -gt 0 ] && [ $i -lt 20 ] && [ "$(tail -c +$s "$f" | head -c 1 | wc -l | tr -d " ")" != 1 ]; do sleep 0.05; i=$((i+1)); s=$(wc -c < "$f" | tr -d " "); done; start=1; if [ "$s" -gt @LIMIT@ ]; then l=$(tail -c +$((s - @LIMIT@ + 1)) "$f" | head -n 1 | wc -c | tr -d " "); start=$((s - @LIMIT@ + l + 1)); fi; n=$((s - start + 1)); if command -v perl >/dev/null 2>&1; then if [ "$n" -gt 0 ]; then tail -c +$start "$f" | head -c $n; fi | perl -ne "BEGIN{\$o=$((start - 1)); print \$o,qq(\\t{\"varp\":\"start\"}\\n)} \$l=length(\$_); if(index(\$_,q(\"uuid\":\"))>=0){s/(?:(?=iVBOR|\/9j\/)([A-Za-z0-9+\/]{6144}))?[A-Za-z0-9+\/=]{200,}/\$1/g; print \$o,qq(\\t),\$_} \$o+=\$l"; elif [ "$n" -gt 0 ]; then tail -c +$start "$f" | head -c $n | LC_ALL=C grep -F "\"uuid\":\"" | bare; fi; echo; echo "{\"varp\":\"history\"}"; exec tail -c +$((s + 1)) -f "$f""#;

/// The lines of the session `@ID@` that begin at the place `@FROM@` or later
/// and before `@BEFORE@`, as [`FEED`] sends its history: the records of the
/// conversation without their encoded data, each with its place in front.
/// The first line is the place of the first line looked at, the last one
/// [`PAGE_END`]. Status 44 when the session has no file there, 47 without a
/// `perl`. (No single quote in here: it is sent inside a pair.)
const PAGE: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; command -v perl >/dev/null 2>&1 || exit 47; exec perl -e "open(F,q(<),\$ARGV[0]) or exit 44; binmode(F); \$o=@FROM@; if(\$o>0){seek(F,\$o-1,0); \$_=<F>; \$o+=length(\$_)-1 if defined(\$_)} print \$o,qq(\\n); while(\$o<@BEFORE@ and defined(\$_=<F>)){\$l=length(\$_); last unless /\\n\\z/; if(index(\$_,q(\"uuid\":\"))>=0){s/(?:(?=iVBOR|\/9j\/)([A-Za-z0-9+\/]{6144}))?[A-Za-z0-9+\/=]{200,}/\$1/g; print \$o,qq(\\t),\$_} \$o+=\$l} print qq(==page==\\n)" "$f""#;
const PAGE_END: &str = "==page==";

/// What is before the start of the session `@ID@`, for one that continues
/// another session (see `transcript::origin`, which this does on the far
/// machine): a line with the id of that session, a tab, and the place in its
/// file up to which it is the same conversation; nothing for a session that
/// begins with its own first message, or whose source has no file there. The
/// last line is [`ORIGIN_END`]. Status 44 when the session has no file there,
/// 47 without a `perl`. (No single quote in here: it is sent inside a pair.)
const ORIGIN: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; command -v perl >/dev/null 2>&1 || exit 47; exec perl -e "open(F,q(<),\$ARGV[0]) or exit 44; binmode(F); \$p=q(); \$d=q(); \$s=0; while(defined(\$_=<F>)){ if(!\$s and index(\$_,q(\"uuid\":\"))>=0){ \$s=1; if(/\"subtype\":\"compact_boundary\"/ and /\"logicalParentUuid\":\"([0-9a-f-]{8,40})\"/){\$p=\$1} else {last} } \$d=\$_ if index(\$_,q(\"type\":\"derived-from\"))>=0 } \$r=q(); if(\$p ne q() and opendir(D,\$ARGV[1])){ (\$own)=\$ARGV[0]=~m{([^/]+)\\.jsonl\\z}; \$k=q(\"uuid\":\").\$p.q(\"); @dirs=grep {!/^\\./} readdir(D); %seen=(\$own=>1); CAND: for \$c (reverse(\$d=~/\"id\":\"([0-9a-f-]{36})\"/g)){ next if \$seen{\$c}++; for \$dir (@dirs){ \$g=\$ARGV[1].q(/).\$dir.q(/).\$c.q(.jsonl); next unless -f \$g; open(G,q(<),\$g) or next; binmode(G); \$o=0; while(defined(\$_=<G>)){ \$o+=length(\$_); if(index(\$_,\$k)>=0){ \$r=\$c.qq(\\t).\$o; last CAND } } } } } print \$r,qq(\\n) if \$r ne q(); print qq(==origin==\\n)" "$f" "$HOME/.claude/projects""#;
const ORIGIN_END: &str = "==origin==";

/// How long a connection to a far machine is kept for the next call, in
/// seconds, and how long a call over a kept connection may take to list the
/// sessions before it is made afresh.
const SHARED_SECONDS: u32 = 300;
const SHARED_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the list of sessions may take, and the first part of the file.
const LIST_TIMEOUT: Duration = Duration::from_secs(12);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(20);
/// The most a far conversation that is followed may write to its file here.
const FEED_MOST_BYTES: libc::rlim_t = 512 * 1024 * 1024;

/// How long passing a file on may take (64 MB at most).
const PUT_TIMEOUT: Duration = Duration::from_secs(180);

/// The line between the records and the process ids in the answer to [`LIST`],
/// and the line after them.
const RUNNING: &str = "==running==";
const LISTED: &str = "==listed==";
/// In front of where `claude` leads there.
const INSTALLED: &str = "==claude==";

/// Every record of a running session, one per line, then the ids of the
/// running processes. (No single quote in here: it is sent inside a pair.)
/// First the version of Claude Code installed there: its native installer links
/// `claude` to a file named by the version.
const LIST: &str = r#"echo "==claude==$(readlink "$HOME/.local/bin/claude" 2>/dev/null)"; for f in "$HOME"/.claude/sessions/*.json; do [ -f "$f" ] && cat "$f" && echo; done; echo ==running==; ps -axo pid="#;

/// Stores what comes in as the file `NAME` in `~/.varp/uploads` (under a free
/// name), removes files there that are older than 14 days, and prints the
/// size and the path of the new file.
const PUT: &str = r#"umask 077; d="$HOME/.varp/uploads"; mkdir -p "$d" && chmod 700 "$d" || exit 45; find "$d" -type f -mtime +14 -exec rm -f {} + 2>/dev/null; f="$d/NAME"; n=0; while [ -e "$f" ]; do n=$((n+1)); f="$d/$n-NAME"; done; cat > "$f" || exit 46; echo "$(wc -c < "$f" | tr -d " ") $f""#;

/// What is known there about the session `@ID@` beyond its record: the report
/// of the add-on (see `agent::addon`), and from Claude Code's own file the
/// numbers it keeps about the account's limits, which account it is, and the
/// names of the models there are.
/// Nothing else of that file is sent: it also holds what is secret.
const NUMBERS: &str = r#"cat "$HOME/.varp/agents/claude/@ID@.json" 2>/dev/null; echo; echo ==usage==; f="$HOME/.claude.json"; sed -n "/^  \"cachedUsageUtilization\": {/,/^  }/p" "$f" 2>/dev/null; echo ==account==; sed -n "/^  \"oauthAccount\": {/,/^  }/p" "$f" 2>/dev/null | grep "^    \"accountUuid\": "; echo ==models==; sed -n "/^  \"additionalModelCostsCache\": {/,/^  }/p" "$f" 2>/dev/null | grep -o "^    \"claude-[a-z0-9-]*\"" | tr -d " \""; echo ==end=="#;

/// The road to the machine a pane is connected to: the arguments for `ssh`
/// up to and including the destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Route(pub Vec<String>);

/// The copy of a far session's file, growing while this lives.
pub(super) struct Feed {
    child: Child,
    path: PathBuf,
    /// Where the call was told which session is wanted; held for as long as
    /// the call runs.
    input: Option<ChildStdin>,
}

/// Why the conversation of a far session did not open.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Missing {
    /// The machine did not answer.
    Machine,
    /// It runs no session of that name, or several.
    Session,
    /// The session has no file there.
    File,
}

impl std::fmt::Debug for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Feed").field("path", &self.path).finish()
    }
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

/// How long the command line of a process is taken as known. Looked up for
/// every far pane with every look (every few seconds, for some hundred panes),
/// while the command line of an `ssh` or `mosh-client` does not change.
const ARGS_KNOWN: Duration = Duration::from_secs(120);

/// The command line of a process, as `ps` shows it. Kept a while by process id.
pub(super) fn args_of(pid: u32) -> Option<String> {
    static KNOWN: Mutex<Vec<(u32, Instant, String)>> = Mutex::new(Vec::new());
    if let Ok(mut known) = KNOWN.lock() {
        known.retain(|(_, at, _)| at.elapsed() < ARGS_KNOWN);
        if let Some((_, _, args)) = known.iter().find(|(known, _, _)| *known == pid) {
            return Some(args.clone());
        }
    }
    let args = args_now(pid)?;
    if let Ok(mut known) = KNOWN.lock() {
        known.push((pid, Instant::now(), args.clone()));
    }
    Some(args)
}

fn args_now(pid: u32) -> Option<String> {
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

/// `-o` options that only say how to reach the machine, kept when a call from here
/// replays the pane's ssh command. Anything that runs a program on this Mac
/// (`ProxyCommand`, `LocalCommand`, `KnownHostsCommand`, `Match exec`) or changes what is
/// trusted is left out: a phone asking for a file or a chat must not run it.
const SSH_KEPT_OPTIONS: &[&str] = &[
    "addressfamily",
    "bindaddress",
    "certificatefile",
    "connecttimeout",
    "hostkeyalias",
    "hostname",
    "identitiesonly",
    "identityfile",
    "port",
    "proxyjump",
    "pubkeyauthentication",
    "serveralivecountmax",
    "serveraliveinterval",
    "user",
];

/// Whether an option's value is kept: `-o` only for the options above, `-F` only for a
/// config file in ~/.ssh, and no value that is empty or looks like another option.
fn kept_value(flag: char, value: &str) -> bool {
    if value.is_empty() || value.starts_with('-') {
        return false;
    }
    match flag {
        'o' => {
            let name = value
                .split(['=', ' ', '\t'])
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            SSH_KEPT_OPTIONS.contains(&name.as_str())
        }
        'F' => {
            let path = std::path::Path::new(value);
            if path
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                return false;
            }
            let home = dirs::home_dir().map(|home| home.join(".ssh"));
            value.starts_with("~/.ssh/") || home.is_some_and(|ssh| path.starts_with(&ssh))
        }
        _ => true,
    }
}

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
                if SSH_ROAD_FLAGS.contains(flag) && !shared && kept_value(flag, value) {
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
    ssh_with(route, script, &[])
}

/// As [`ssh`], with more options of this module's own in front.
fn ssh_with(route: &Route, script: &str, options: &[&str]) -> Command {
    debug_assert!(!script.contains('\''));
    let mut command = Command::new(SSH);
    command
        .args(options)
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

/// Takes away the copies an earlier run of the app left behind (it quit or was updated
/// while a copy was open): the ones whose process is gone.
fn sweep_left(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let own = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_str()
            .and_then(|name| name.strip_prefix("varp-far-"))
        else {
            continue;
        };
        let Some(pid) = rest
            .split('-')
            .nth(1)
            .and_then(|pid| pid.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == own || pid == 0 {
            continue;
        }
        // SAFETY: signal 0 only asks whether the process exists.
        let gone = unsafe { libc::kill(pid as libc::pid_t, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn temporary_file(kind: &str) -> std::io::Result<(File, PathBuf)> {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(|| sweep_left(&std::env::temp_dir()));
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

/// The records of the sessions that run on the far machine, from the answer
/// to [`LIST`].
fn running(listing: &str) -> Vec<Record> {
    let (records, running) = listing.split_once(RUNNING).unwrap_or((listing, ""));
    let installed = records
        .lines()
        .find_map(|line| line.strip_prefix(INSTALLED))
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or_default()
        .to_owned();
    let running: HashSet<u32> = running
        .split_whitespace()
        .filter_map(|pid| pid.parse().ok())
        .collect();
    records
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|value| sessions::record(&value))
        .filter(|record: &Record| running.contains(&record.pid))
        .map(|mut record| {
            record.update = sessions::newer(&record.version, &installed);
            record
        })
        .collect()
}

/// The session ids of the running sessions on the far machine that carry
/// `name`, from the answer to [`LIST`].
fn named_sessions(listing: &str, name: &str) -> Vec<String> {
    running(listing)
        .into_iter()
        .filter(|record| record.name == name)
        .map(|record| record.session)
        .collect()
}

/// How long the list of a far machine's sessions answers the next question
/// too.
const SESSIONS_FRESH: Duration = Duration::from_secs(4);

/// How long a far machine that did not answer is not asked again: every try
/// waits for its timeouts, and a machine that refuses the login would see a
/// new attempt with every look.
const SESSIONS_AWAY: Duration = Duration::from_secs(30);

/// How long a list that is no longer fresh still answers, while a newer one
/// is asked for meanwhile: looks that come every few seconds (the phone's list
/// of tabs, the push watcher) never wait for the far machine. A look after a
/// longer pause waits for a new list, as before.
const SESSIONS_STALE: Duration = Duration::from_secs(15);

/// What is known of a far machine's sessions: when asked, the answer, and
/// whether a newer list is being asked for now.
type KnownSessions = Vec<(Route, Instant, Option<Vec<Record>>, bool)>;
static KNOWN_SESSIONS: Mutex<KnownSessions> = Mutex::new(Vec::new());

/// The sessions that run on the far machine. `None` when it does not answer.
/// Asked once for many panes, and again at the earliest after
/// [`SESSIONS_FRESH`]: then the list before answers, up to [`SESSIONS_STALE`],
/// while a thread asks for the new one.
pub(super) fn sessions(route: &Route) -> Option<Vec<Record>> {
    if let Ok(mut known) = KNOWN_SESSIONS.lock() {
        known.retain(|(_, at, records, asking)| {
            *asking
                || at.elapsed()
                    < if records.is_some() {
                        SESSIONS_STALE
                    } else {
                        SESSIONS_AWAY
                    }
        });
        if let Some(entry) = known.iter_mut().find(|(at, _, _, _)| at == route) {
            let stale = entry.1.elapsed() >= fresh_for(entry.2.is_some());
            if stale && !entry.3 && entry.2.is_some() {
                entry.3 = true;
                let route = route.clone();
                let refresh = std::thread::Builder::new()
                    .name("far-sessions".into())
                    .spawn(move || {
                        // Whatever happens in here, the route is not left marked as
                        // being asked for: the next look asks again.
                        let _done = Asked(route.clone());
                        let records = list_sessions(&route);
                        if let Ok(mut known) = KNOWN_SESSIONS.lock() {
                            known.retain(|(at, _, _, _)| *at != route);
                            known.push((route, Instant::now(), records, false));
                        }
                    });
                if refresh.is_err() {
                    entry.3 = false;
                }
            }
            if !stale || entry.2.is_some() {
                return entry.2.clone();
            }
        }
    }
    let records = list_sessions(route);
    if let Ok(mut known) = KNOWN_SESSIONS.lock() {
        known.retain(|(at, _, _, _)| at != route);
        known.push((route.clone(), Instant::now(), records.clone(), false));
    }
    records
}

/// Clears the mark that a far machine's list is being asked for, when the
/// thread that asks ends in any way.
struct Asked(Route);

impl Drop for Asked {
    fn drop(&mut self) {
        if let Ok(mut known) = KNOWN_SESSIONS.lock() {
            if let Some(entry) = known.iter_mut().find(|(at, _, _, _)| *at == self.0) {
                entry.3 = false;
            }
        }
    }
}

fn list_sessions(route: &Route) -> Option<Vec<Record>> {
    // A list that takes long says nothing about the kept connection, over
    // which a conversation may be followed: it is left as it is.
    reach(route, false, |options, timeout| {
        printed(ssh_with(route, LIST, options), timeout).ok_or(Missing::Machine)
    })
    .ok()
    .map(|listing| running(&listing))
}

/// Prints, for each of the newest conversations kept on the far machine, a
/// line `==file==` and then every name and every time in the end of its file,
/// in their order there. (No single quote in here: it is sent inside a pair.)
const NAMED: &str = r#"ls -t "$HOME"/.claude/projects/*/*.jsonl 2>/dev/null | head -n 2000 | while IFS= read -r f; do echo ==file==; tail -c 262144 "$f" | LC_ALL=C grep -a -o -e "\"customTitle\":\"[^\"]*\"" -e "\"timestamp\":\"20[0-9T:.-]*Z\""; done; echo ==named=="#;
const NAMED_FILE: &str = "==file==";
const NAMED_END: &str = "==named==";

/// Reading the ends of some hundred files takes the far machine a moment.
const NAMED_TIMEOUT: Duration = Duration::from_secs(40);

/// How long the conversations kept on a far machine answer the next question
/// too: the ones that matter here have ended and do not change, and a session
/// that runs says for itself when it last did something.
const NAMED_FRESH: Duration = Duration::from_secs(600);
const NAMED_AWAY: Duration = Duration::from_secs(120);

/// The names and times in the answer to [`NAMED`]. `None` when the answer is
/// not whole.
fn named_found(printed: &str) -> Option<Vec<(String, u64)>> {
    let (files, _) = printed.rsplit_once(NAMED_END)?;
    Some(
        files
            .split(NAMED_FILE)
            .filter_map(|file| super::named::said(file.as_bytes()))
            .filter_map(|said| Some((said.name, said.at?)))
            .collect(),
    )
}

/// The conversations kept on the far machine that carry a name, and when each
/// session last did something. `None` when the machine does not answer. Asked
/// again at the earliest after [`NAMED_FRESH`].
pub(super) fn named(route: &Route) -> Option<Vec<(String, u64)>> {
    type Known = Vec<(Route, Instant, Option<Vec<(String, u64)>>)>;
    static KNOWN: Mutex<Known> = Mutex::new(Vec::new());
    if let Ok(mut known) = KNOWN.lock() {
        known.retain(|(_, at, found)| {
            at.elapsed()
                < if found.is_some() {
                    NAMED_FRESH
                } else {
                    NAMED_AWAY
                }
        });
        if let Some((_, _, found)) = known.iter().find(|(at, _, _)| at == route) {
            return found.clone();
        }
    }
    let found = reach(route, false, |options, timeout| {
        printed(ssh_with(route, NAMED, options), timeout.max(NAMED_TIMEOUT)).ok_or(Missing::Machine)
    })
    .ok()
    .and_then(|printed| named_found(&printed));
    if let Ok(mut known) = KNOWN.lock() {
        known.push((route.clone(), Instant::now(), found.clone()));
    }
    found
}

/// How long an answer about a far machine's sessions stands: its list for
/// [`SESSIONS_FRESH`], "it does not answer" for [`SESSIONS_AWAY`].
fn fresh_for(answered: bool) -> Duration {
    if answered {
        SESSIONS_FRESH
    } else {
        SESSIONS_AWAY
    }
}

/// What a call prints. `None` when it fails or takes longer than `timeout`.
pub(super) fn printed(mut command: Command, timeout: Duration) -> Option<String> {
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

/// What a script prints on the far machine. It may be run a second time when the first answer was
/// lost on the way: that is the script's to notice.
pub(super) fn script(route: &Route, script: &str, timeout: Duration) -> Option<String> {
    reach(route, false, |options, _| {
        printed(ssh_with(route, script, options), timeout).ok_or(Missing::Machine)
    })
    .ok()
}

fn page_script(id: &str, from: u64, before: u64) -> String {
    PAGE.replace("@ID@", id)
        .replace("@FROM@", &from.to_string())
        .replace("@BEFORE@", &before.to_string())
}

/// What [`PAGE`] printed, as `transcript::lines_between` answers.
fn page_lines(printed: &str) -> Option<(u64, Vec<(u64, Vec<u8>)>)> {
    let body = printed.strip_suffix('\n')?.strip_suffix(PAGE_END)?;
    let (first, body) = body.split_once('\n')?;
    let first = first.parse().ok()?;
    let mut lines = Vec::new();
    for line in body.split_inclusive('\n') {
        let (place, record) = line.split_once('\t')?;
        lines.push((place.parse().ok()?, record.as_bytes().to_vec()));
    }
    Some((first, lines))
}

/// The lines of the session `id` on the far machine between two places of
/// its file (see `transcript::lines_between`). `None` when the machine does
/// not answer, has no `perl`, or no file for that session.
pub(super) fn lines_between(
    route: &Route,
    id: &str,
    from: u64,
    before: u64,
) -> Option<(u64, Vec<(u64, Vec<u8>)>)> {
    if !transcript::valid_id(id) {
        return None;
    }
    let script = page_script(id, from, before);
    // As for the list of sessions: a call that fails says nothing about the
    // kept connection, over which the conversation is followed.
    let printed = reach(route, false, |options, _| {
        let options = [options, &["-o", "Compression=yes"]].concat();
        printed(ssh_with(route, &script, &options), HISTORY_TIMEOUT).ok_or(Missing::Machine)
    })
    .ok()?;
    page_lines(&printed)
}

/// The records of the session `@ID@` that may hold a picture of the item
/// `@ITEM@`: looked for from the end of its file, then in all of it.
const PICTURE: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; for n in 64000000 4000000000; do tail -c $n "$f" | LC_ALL=C grep -F "@ITEM@" | LC_ALL=C grep -F "\"base64\"" | LC_ALL=C grep -v "^{\"type\":\"api-request" | tail -n 3 | grep . && exit 0; done; exit 0"#;

/// The same for the step `@ITEM@`: its call and what came back, without the data of pictures.
const STEP: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; bare() { if command -v perl >/dev/null 2>&1; then perl -pe "s/[A-Za-z0-9+\/=]{4000,}//g"; else cat; fi; }; for n in 64000000 4000000000; do tail -c $n "$f" | LC_ALL=C grep -F "@ITEM@" | LC_ALL=C grep -F "\"message\"" | LC_ALL=C grep -v "^{\"type\":\"api-request" | tail -n 6 | bare | grep . && exit 0; done; exit 0"#;

fn picture_script(id: &str, item: &str) -> Option<String> {
    item_script(PICTURE, id, item)
}

fn item_script(script: &str, id: &str, item: &str) -> Option<String> {
    (transcript::valid_id(id) && super::pictures::valid(item))
        .then(|| script.replace("@ID@", id).replace("@ITEM@", item))
}

/// The records of the session `id` on the far machine that may hold a picture
/// of `item`. None when the machine does not answer.
pub(super) fn lines_with(route: &Route, id: &str, item: &str) -> Vec<Vec<u8>> {
    lines_of(route, picture_script(id, item))
}

/// The records of the session `id` on the far machine that name the step `item`.
pub(super) fn records_with(route: &Route, id: &str, item: &str) -> Vec<Vec<u8>> {
    lines_of(route, item_script(STEP, id, item))
}

fn lines_of(route: &Route, script: Option<String>) -> Vec<Vec<u8>> {
    let Some(script) = script else {
        return Vec::new();
    };
    reach(route, false, |options, _| {
        printed(ssh_with(route, &script, options), HISTORY_TIMEOUT).ok_or(Missing::Machine)
    })
    .map(|printed| {
        printed
            .lines()
            .map(|line| line.as_bytes().to_vec())
            .collect()
    })
    .unwrap_or_default()
}

/// What [`NUMBERS`] printed: the report as it stands, and the account's
/// numbers in the form of Claude Code's own file.
fn numbers_found(printed: &str) -> Option<(Option<String>, Option<Value>, Vec<String>)> {
    let (report, rest) = printed.split_once("\n==usage==\n")?;
    let (usage, rest) = rest.split_once("==account==\n")?;
    let (account, rest) = rest.split_once("==models==\n")?;
    let models = rest
        .strip_suffix("==end==\n")?
        .lines()
        .map(str::to_owned)
        .collect();
    let object = |members: &str| {
        let members = members.trim().trim_end_matches(',');
        serde_json::from_str::<Value>(&format!("{{{members}}}"))
            .ok()
            .filter(|object| object.as_object().is_some_and(|object| !object.is_empty()))
    };
    let usage = object(usage).map(|mut config| {
        if let Some(account) = object(account) {
            config["oauthAccount"] = account;
        }
        config
    });
    let report = report.trim();
    Some((
        (!report.is_empty()).then(|| report.to_owned()),
        usage,
        models,
    ))
}

/// The report of the add-on for the session `id` on the far machine, and the
/// account's numbers and the models there. `None` when the machine does not answer.
pub(super) fn numbers(
    route: &Route,
    id: &str,
) -> Option<(Option<String>, Option<Value>, Vec<String>)> {
    if !transcript::valid_id(id) {
        return None;
    }
    let script = NUMBERS.replace("@ID@", id);
    let printed = reach(route, false, |options, timeout| {
        printed(ssh_with(route, &script, options), timeout).ok_or(Missing::Machine)
    })
    .ok()?;
    numbers_found(&printed)
}

fn origin_script(id: &str) -> String {
    ORIGIN.replace("@ID@", id)
}

/// What [`ORIGIN`] printed. `None` when the answer is not whole.
fn origin_found(printed: &str) -> Option<Option<(String, u64)>> {
    let body = printed.strip_suffix('\n')?.strip_suffix(ORIGIN_END)?;
    if body.is_empty() {
        return Some(None);
    }
    let (id, before) = body.strip_suffix('\n')?.split_once('\t')?;
    if !transcript::valid_id(id) {
        return None;
    }
    Some(Some((id.to_owned(), before.parse().ok()?)))
}

/// The session that the session `id` on the far machine continues, and the
/// place in that session's file up to which it is the same conversation (see
/// `transcript::origin`). `None` when there is none, when the machine does
/// not answer, or has no `perl`.
pub(super) fn origin(route: &Route, id: &str) -> Option<(String, u64)> {
    if !transcript::valid_id(id) {
        return None;
    }
    let script = origin_script(id);
    let printed = reach(route, false, |options, _| {
        printed(ssh_with(route, &script, options), HISTORY_TIMEOUT).ok_or(Missing::Machine)
    })
    .ok()?;
    origin_found(&printed)?
}

fn feed_script() -> String {
    FEED.replace("@LIST@", LIST)
        .replace("@LIMIT@", &HISTORY_BYTES.to_string())
}

/// Whether the copy holds the whole history: the line that ends it is there.
/// `seen` is how far the copy has been looked through.
fn history_here(path: &Path, seen: &mut u64) -> bool {
    let from = seen.saturating_sub(HISTORY_END.len() as u64);
    let mut added = Vec::new();
    let read = File::open(path).and_then(|mut file| {
        file.seek(SeekFrom::Start(from))?;
        file.read_to_end(&mut added)
    });
    if read.is_err() {
        return false;
    }
    *seen = from + added.len() as u64;
    added
        .windows(HISTORY_END.len())
        .any(|part| part == HISTORY_END)
}

/// What the call has listed so far, once the whole list is there.
fn listed(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let (listing, _) = text.split_once(LISTED)?;
    Some(listing.to_owned())
}

/// Where the socket of the connection that calls over `route` share is, when
/// there is a place for it.
fn shared_socket(route: &Route) -> Option<String> {
    use std::hash::{Hash as _, Hasher as _};

    let dir = PathBuf::from(std::env::var_os("HOME")?)
        .join(".varp")
        .join("far");
    let place = dir.to_str()?;
    // A socket's path is short, and ssh adds to it while it makes one; the
    // value of an option cannot hold a blank, and `%` means something in it.
    if place.len() > 60 || place.contains(|c: char| c.is_whitespace() || c == '"' || c == '%') {
        return None;
    }
    std::fs::create_dir_all(&dir).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    route.0.hash(&mut hasher);
    Some(format!("{place}/{:016x}", hasher.finish()))
}

/// Makes `call` over the connection that is kept for `route`, and on a
/// connection of its own when there is none to keep or the kept one gives no
/// answer. `call` gets the options for `ssh` and the time the machine has to
/// answer.
fn reach<T>(
    route: &Route,
    end_kept: bool,
    call: impl Fn(&[&str], Duration) -> Result<T, Missing>,
) -> Result<T, Missing> {
    if let Some(socket) = shared_socket(route) {
        let path = format!("ControlPath={socket}");
        let keep = format!("ControlPersist={SHARED_SECONDS}");
        // Compressed, whichever call makes the connection: what is sent over
        // it is text.
        let options = [
            "-o",
            "ControlMaster=auto",
            "-o",
            &path,
            "-o",
            &keep,
            "-o",
            "Compression=yes",
        ];
        match call(&options, SHARED_LIST_TIMEOUT) {
            // The kept connection is of no use (any more): it is told to end
            // and its socket goes, so that the next call makes a new one. This
            // call is made on a connection of its own.
            Err(Missing::Machine) if !end_kept => {}
            Err(Missing::Machine) => {
                let mut close = Command::new(SSH);
                close
                    .args(options)
                    .args(["-O", "exit"])
                    .args(&route.0)
                    .stdin(Stdio::null())
                    .stderr(Stdio::null());
                let _ = printed(close, Duration::from_secs(1));
                let _ = std::fs::remove_file(&socket);
            }
            other => return other,
        }
    }
    call(&["-o", "ControlPath=none"], LIST_TIMEOUT)
}

/// Finds the one running session called `name` on the far machine, starts
/// the copy of its file and waits until its history is here. Answers the
/// session's id with the copy.
pub(super) fn open(route: &Route, name: &str) -> Result<(String, Feed), Missing> {
    reach(route, true, |options, timeout| {
        open_with(route, name, options, timeout)
    })
}

fn open_with(
    route: &Route,
    name: &str,
    options: &[&str],
    list_timeout: Duration,
) -> Result<(String, Feed), Missing> {
    let (file, path) = temporary_file("feed").map_err(|_| Missing::Machine)?;
    let Ok((list, list_path)) = temporary_file("list") else {
        let _ = std::fs::remove_file(&path);
        return Err(Missing::Machine);
    };
    // Compressed: what is sent is text, and several times smaller that way.
    let options = [options, &["-o", "Compression=yes"]].concat();
    let mut call = ssh_with(route, &feed_script(), &options);
    // The file it writes may not grow past FEED_MOST_BYTES: the system stops the call.
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: only setrlimit runs between fork and exec.
        unsafe {
            call.pre_exec(|| {
                let limit = libc::rlimit {
                    rlim_cur: FEED_MOST_BYTES,
                    rlim_max: FEED_MOST_BYTES,
                };
                if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = match call.stdin(Stdio::piped()).stdout(file).stderr(list).spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&list_path);
            return Err(Missing::Machine);
        }
    };
    let mut feed = Feed {
        child,
        path,
        input: None,
    };
    let deadline = Instant::now() + list_timeout;
    let listing = loop {
        if let Some(listing) = listed(&list_path) {
            break Some(listing);
        }
        if Instant::now() >= deadline || !matches!(feed.child.try_wait(), Ok(None)) {
            // The call may have ended right after its last line.
            break listed(&list_path);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = std::fs::remove_file(&list_path);
    let mut found = named_sessions(&listing.ok_or(Missing::Machine)?, name).into_iter();
    let id = match (found.next(), found.next()) {
        (Some(id), None) if transcript::valid_id(&id) => id,
        _ => return Err(Missing::Session),
    };
    let mut input = feed.child.stdin.take().ok_or(Missing::Machine)?;
    writeln!(input, "{id}")
        .and_then(|()| input.flush())
        .map_err(|_| Missing::Machine)?;
    feed.input = Some(input);

    let deadline = Instant::now() + HISTORY_TIMEOUT;
    let mut seen = 0;
    loop {
        if history_here(&feed.path, &mut seen) {
            return Ok((id, feed));
        }
        let late = Instant::now() >= deadline;
        // Slow, but coming: what is still missing arrives as new lines.
        if late && seen > 0 {
            return Ok((id, feed));
        }
        // The call ended (no such file, no connection) or nothing came.
        if late || !matches!(feed.child.try_wait(), Ok(None)) {
            return Err(Missing::File);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_conversations_a_far_machine_lists_are_read_by_name() {
        let printed = concat!(
            "==file==\n",
            "\"timestamp\":\"2026-12-16T10:00:00.000Z\"\n",
            "\"customTitle\":\"LINKS\"\n",
            "\"timestamp\":\"2026-12-16T11:00:00.000Z\"\n",
            "==file==\n",
            "\"timestamp\":\"2026-12-16T09:00:00.000Z\"\n",
            "==file==\n",
            "\"customTitle\":\"NO TIME\"\n",
            "==file==\n",
            "\"customTitle\":\"POWER\"\n",
            "\"timestamp\":\"2026-12-16T10:00:00.000Z\"\n",
            "==named==\n",
        );
        assert_eq!(
            named_found(printed),
            Some(vec![
                ("LINKS".to_owned(), 1_797_418_800_000),
                ("POWER".to_owned(), 1_797_415_200_000),
            ])
        );
        // An answer that was cut off is none.
        assert_eq!(named_found("==file==\n\"customTitle\":\"LINKS\"\n"), None);
        assert_eq!(named_found("==named==\n"), Some(Vec::new()));
        assert!(!NAMED.contains('\''));
    }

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
        // Options that would run a program here, or a config from elsewhere, are not kept.
        assert_eq!(
            ssh_route(
                "ssh -o ProxyCommand=nc%20evil -oLocalCommand=x -F /tmp/cfg -o Port=22 me@mini"
            ),
            route_of(&["-o", "Port=22", "me@mini"])
        );
        assert_eq!(
            ssh_route("ssh -F ~/.ssh/work me@mini"),
            route_of(&["-F", "~/.ssh/work", "me@mini"])
        );
        assert_eq!(
            ssh_route("ssh -F ~/.ssh/../../tmp/cfg me@mini"),
            route_of(&["me@mini"])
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
                       {\"pid\":12,\"sessionId\":\"2cf8fd38-3e6b-49d2-a58f-d901af602c29\",\"name\":\"OTHER\",\"cwd\":\"/home/me/side\",\"status\":\"busy\",\"statusUpdatedAt\":1797142340315,\"updatedAt\":1797142340999}\n\
                       not a record\n==running==\n    1\n   10\n   12\n";
        assert_eq!(
            named_sessions(listing, "WORK"),
            ["0cf8fd38-3e6b-49d2-a58f-d901af602c29"]
        );
        assert!(named_sessions(listing, "GONE").is_empty());
        assert!(named_sessions("", "WORK").is_empty());
        // The running ones, with the folder each runs in.
        let running = running(listing);
        let folders: Vec<(&str, &str)> = running
            .iter()
            .map(|record| (record.name.as_str(), record.cwd.as_str()))
            .collect();
        assert_eq!(folders, [("WORK", ""), ("OTHER", "/home/me/side")]);
        // What each is doing and since when, where the record says so.
        assert_eq!((running[0].status.as_str(), running[0].updated), ("", 0));
        assert_eq!(
            (running[1].status.as_str(), running[1].updated),
            ("busy", 1_797_142_340_315)
        );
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
        assert!(!NUMBERS.contains('\''));
        assert!(!put_script("a.jpg").unwrap().contains('\''));
        assert!(!feed_script().contains('\''));
        assert!(!page_script("0cf8fd38-3e6b-49d2-a58f-d901af602c29", 1, 2).contains('\''));
        assert!(!origin_script("0cf8fd38-3e6b-49d2-a58f-d901af602c29").contains('\''));
        let session = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        assert!(
            !picture_script(session, "toolu_01ABC")
                .unwrap()
                .contains('\'')
        );
        assert_eq!(picture_script(session, "toolu_01$(id)"), None);
    }

    #[test]
    fn the_records_with_a_far_picture() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".claude/projects/-x");
        std::fs::create_dir_all(&folder).unwrap();
        let session = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let wanted = r#"{"type":"user","x":"toolu_01ABC","source":{"type":"base64","data":"AA"}}"#;
        let others = concat!(
            r#"{"type":"api-request-blob","x":"toolu_01ABC","source":{"type":"base64"}}"#,
            "\n",
            r#"{"type":"assistant","x":"toolu_01ABC"}"#,
            "\n",
            r#"{"type":"user","x":"toolu_01XYZ","source":{"type":"base64"}}"#,
        );
        std::fs::write(
            folder.join(format!("{session}.jsonl")),
            format!("{wanted}\n{others}\n"),
        )
        .unwrap();
        let run = |item: &str| {
            let output = Command::new("/bin/sh")
                .args(["-c", &picture_script(session, item).unwrap()])
                .env("HOME", home.path())
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(run("toolu_01ABC"), format!("{wanted}\n"));
        assert_eq!(run("toolu_01None"), "");
    }

    /// The script itself, run by this machine's own shell.
    #[test]
    fn the_numbers_of_a_far_session() {
        let home = tempfile::tempdir().unwrap();
        let run = || {
            let output = Command::new("/bin/sh")
                .args(["-c", &NUMBERS.replace("@ID@", "0cf8fd38")])
                .env("HOME", home.path())
                .output()
                .unwrap();
            String::from_utf8(output.stdout).unwrap()
        };
        assert_eq!(numbers_found(&run()), Some((None, None, Vec::new())));

        let config = serde_json::json!({
            "additionalModelCostsCache": {"claude-opus-5-6": {"inputTokens": 5}, "claude-haiku-4-5-20251001": {}, "secret": {}},
            "apiKey": "secret",
            "cachedUsageUtilization": {"fetchedAtMs": 5, "utilization": {"limits": [{"percent": 3}]}},
            "oauthAccount": {"accountUuid": "u-1", "emailAddress": "secret"},
            "zeta": {"accountUuid": "other"},
        });
        let text = serde_json::to_string_pretty(&config).unwrap();
        std::fs::write(home.path().join(".claude.json"), text).unwrap();
        let reports = home.path().join(".varp/agents/claude");
        std::fs::create_dir_all(&reports).unwrap();
        std::fs::write(reports.join("0cf8fd38.json"), "{\"at\":1,\"status\":{}}\n").unwrap();
        let printed = run();
        assert!(!printed.contains("secret"));
        let (report, usage, models) = numbers_found(&printed).unwrap();
        assert_eq!(models, ["claude-haiku-4-5-20251001", "claude-opus-5-6"]);
        assert_eq!(report.as_deref(), Some("{\"at\":1,\"status\":{}}"));
        let usage = usage.unwrap();
        assert_eq!(
            usage["cachedUsageUtilization"],
            config["cachedUsageUtilization"]
        );
        assert_eq!(
            usage["oauthAccount"],
            serde_json::json!({"accountUuid": "u-1"})
        );
    }

    /// The script itself, run by this machine's own shell: a forked session
    /// names the session it came from and where in that one it begins, as
    /// `transcript::origin` finds it on this machine.
    #[test]
    fn the_origin_of_a_forked_session() {
        let home = std::env::temp_dir().join(format!("varp-far-origin-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        let elsewhere = home.join(".claude").join("projects").join("q");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let (source, other, fork) = (
            "11111111-aaaa-4aaa-8aaa-111111111111",
            "22222222-bbbb-4bbb-8bbb-222222222222",
            "33333333-cccc-4ccc-8ccc-333333333333",
        );
        let last = "44444444-dddd-4ddd-8ddd-444444444444";
        let before = format!(
            "{{\"type\":\"custom-title\"}}\n{{\"type\":\"user\",\"uuid\":\"u1\"}}\n{{\"parentUuid\":\"u1\",\"type\":\"assistant\",\"uuid\":\"{last}\"}}\n"
        );
        std::fs::write(
            elsewhere.join(format!("{source}.jsonl")),
            format!("{before}{{\"type\":\"user\",\"uuid\":\"u2\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            project.join(format!("{other}.jsonl")),
            "{\"type\":\"user\",\"uuid\":\"x1\"}\n",
        )
        .unwrap();
        let derived = format!(
            "{{\"type\":\"derived-from\",\"sessions\":[{{\"type\":\"claude_code_session\",\"id\":\"{source}\",\"via\":\"fork\"}},{{\"type\":\"claude_code_session\",\"id\":\"{other}\",\"via\":\"resume\"}},{{\"type\":\"claude_code_session\",\"id\":\"{fork}\",\"via\":\"compact\"}}]}}\n"
        );
        let fork_path = project.join(format!("{fork}.jsonl"));
        std::fs::write(
            &fork_path,
            format!(
                "{{\"type\":\"mode\"}}\n{{\"parentUuid\":null,\"logicalParentUuid\":\"{last}\",\"type\":\"system\",\"subtype\":\"compact_boundary\",\"uuid\":\"b1\"}}\n{{\"type\":\"user\",\"uuid\":\"u3\"}}\n{derived}"
            ),
        )
        .unwrap();
        let asked = |id: &str| {
            let mut call = Command::new("/bin/sh");
            call.args(["-c", &origin_script(id)])
                .env("HOME", &home)
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            printed(call, Duration::from_secs(10)).and_then(|printed| origin_found(&printed))
        };
        let expected = Some((source.to_owned(), before.len() as u64));
        assert_eq!(asked(fork), Some(expected.clone()));
        // The same answer as for a session of this machine.
        let here = transcript::origin(&fork_path, fork, |id| transcript::session_file(&home, id));
        assert_eq!(here, expected);
        // A session that begins with its own first message; one without a file.
        assert_eq!(asked(source), Some(None));
        assert_eq!(asked("55555555-eeee-4eee-8eee-555555555555"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Runs the script with this machine's own shell in the home folder
    /// `home`, waits for its list and asks for the session `id`. Answers the
    /// call, the copy it writes, and its input.
    fn started(home: &Path, id: &str) -> (Child, PathBuf, ChildStdin) {
        let sessions = home.join(".claude").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("1.json"),
            format!(
                "{{\"pid\":{},\"sessionId\":\"{id}\",\"name\":\"WORK\"}}",
                std::process::id()
            ),
        )
        .unwrap();
        let (out, path) = temporary_file("test").unwrap();
        let (list, list_path) = temporary_file("test-list").unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &feed_script()])
            .env("HOME", home)
            .stdin(Stdio::piped())
            .stdout(out)
            .stderr(list)
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let listing = loop {
            if let Some(listing) = listed(&list_path) {
                break listing;
            }
            assert!(Instant::now() < deadline, "the list did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        };
        let _ = std::fs::remove_file(&list_path);
        // The record of the session, and this process among the running ones.
        assert_eq!(named_sessions(&listing, "WORK"), vec![id.to_owned()]);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{id}").unwrap();
        input.flush().unwrap();
        (child, path, input)
    }

    /// The script itself, run by this machine's own shell on a session file
    /// made for the test: the history starts at a line and comes without the
    /// encoded data, the line that ends it follows, and then what is added
    /// later.
    #[test]
    fn the_feed_sends_the_history_and_what_follows() {
        use std::io::Write as _;

        let home = std::env::temp_dir().join(format!("varp-far-test-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let id = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let file = project.join(format!("{id}.jsonl"));
        let line = format!("{{\"uuid\":\"u\",\"n\":\"{}\"}}\n", "x.".repeat(500_000));
        let mut written = std::fs::File::create(&file).unwrap();
        for _ in 0..6 {
            written.write_all(line.as_bytes()).unwrap();
        }
        // Bookkeeping between the records of the conversation is left out.
        written
            .write_all(b"{\"type\":\"api-request\",\"n\":1}\n")
            .unwrap();
        let picture = format!(
            "{{\"uuid\":\"u\",\"data\":\"{}\",\"n\":\"last\"}}\n",
            "iVBORw0KGgo+/A9=".repeat(20_000)
        );
        written.write_all(picture.as_bytes()).unwrap();
        written.flush().unwrap();

        let (mut child, path, _input) = started(&home, id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = 0;
        while !history_here(&path, &mut seen) {
            assert!(Instant::now() < deadline, "the history did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        // Five whole lines fit, and the last line without what it carried;
        // each with its place in the file in front, after the line that says
        // where the look began.
        let long = line.len();
        let mut history = format!("{long}\t{{\"varp\":\"start\"}}\n");
        for index in 1..=5 {
            history += &format!("{}\t{line}", index * long);
        }
        history += &format!(
            "{}\t{{\"uuid\":\"u\",\"data\":\"\",\"n\":\"last\"}}\n\n{{\"varp\":\"history\"}}\n",
            6 * long + 29
        );
        let copy = std::fs::read(&path).unwrap();
        assert_eq!(copy.len(), history.len());
        assert!(copy == history.as_bytes());

        written.write_all(b"{\"n\":\"new\"}\n").unwrap();
        written.flush().unwrap();
        while std::fs::metadata(&path).unwrap().len() < (history.len() + 12) as u64 {
            assert!(Instant::now() < deadline, "the new line did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        let copy = std::fs::read(&path).unwrap();
        assert!(copy.ends_with(b"{\"varp\":\"history\"}\n{\"n\":\"new\"}\n"));

        // The part before, asked for by places: the whole lines that begin in
        // there, and where the first of them is.
        let page = |from: usize, before: usize| {
            let mut call = Command::new("/bin/sh");
            call.args(["-c", &page_script(id, from as u64, before as u64)])
                .env("HOME", &home)
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            page_lines(&printed(call, Duration::from_secs(10)).unwrap()).unwrap()
        };
        let (first, lines) = page(0, long);
        assert_eq!(first, 0);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, 0);
        assert!(lines[0].1 == line.as_bytes());
        // From inside the first line on: it belongs to what is before.
        let (first, lines) = page(10, 2 * long + 5);
        assert_eq!(first, long as u64);
        assert_eq!(
            lines.iter().map(|(place, _)| *place).collect::<Vec<_>>(),
            vec![long as u64, 2 * long as u64]
        );
        // From the start of a line on: that line is there.
        let (first, lines) = page(long, long + 1);
        assert_eq!((first, lines.len()), (long as u64, 1));
        // Nothing begins in a stretch inside one line.
        let (first, lines) = page(10, 20);
        assert_eq!((first, lines.len()), (long as u64, 0));
        // Bookkeeping is passed over, the encoded data is gone.
        let (_, lines) = page(6 * long, 7 * long);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, (6 * long + 29) as u64);
        assert!(lines[0].1 == b"{\"uuid\":\"u\",\"data\":\"\",\"n\":\"last\"}\n");

        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// Of a picture so much comes along that its size can be told, in the
    /// history and in a part from before.
    #[test]
    fn a_picture_from_far_says_how_large_it_is() {
        use base64::Engine as _;

        let home = std::env::temp_dir().join(format!("varp-far-picture-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let id = "1cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let mut noise = 7u32;
        let picture = image::RgbImage::from_fn(200, 90, |_, _| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(noise >> 24) as u8, (noise >> 16) as u8, (noise >> 8) as u8])
        });
        let mut png = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(png.into_inner());
        assert!(data.len() > 50_000);
        let line = serde_json::json!({"type": "user", "uuid": "u-picture", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": [
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}},
                {"type": "text", "text": "x".repeat(300)}]}]}});
        std::fs::write(project.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();

        let (mut child, path, _input) = started(&home, id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = 0;
        while !history_here(&path, &mut seen) {
            assert!(Instant::now() < deadline, "the history did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        let copy = std::fs::read(&path).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let mut call = Command::new("/bin/sh");
        call.args(["-c", &page_script(id, 0, 10)])
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let (_, page) = page_lines(&printed(call, Duration::from_secs(10)).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&home);

        assert!(copy.len() < 10_000, "{}", copy.len());
        let history = String::from_utf8(copy).unwrap();
        let first = history
            .lines()
            .find(|line| line.contains("toolu_1"))
            .unwrap();
        let first = first.split_once('\t').unwrap().1.as_bytes().to_vec();
        for line in [first, page[0].1.clone()] {
            let record: Value = serde_json::from_slice(&line).unwrap();
            assert_eq!(
                super::super::pictures::sizes(&record["message"]["content"][0]["content"]),
                [serde_json::json!([200, 90])]
            );
        }
    }

    /// An empty session file, and one whose last line is still being written.
    #[test]
    fn the_feed_of_a_short_file() {
        use std::io::Write as _;

        let home = std::env::temp_dir().join(format!("varp-far-short-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let id = "1cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let mut written = std::fs::File::create(project.join(format!("{id}.jsonl"))).unwrap();
        let (mut child, path, _input) = started(&home, id);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = 0;
        while !history_here(&path, &mut seen) {
            assert!(
                Instant::now() < deadline,
                "the end of the history did not arrive"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            std::fs::read(&path).unwrap(),
            [b"0\t{\"varp\":\"start\"}\n", HISTORY_END].concat()
        );
        written.write_all(b"{\"n\":\"first\"}\n").unwrap();
        written.flush().unwrap();
        while std::fs::metadata(&path).unwrap().len() < (HISTORY_END.len() + 19 + 14) as u64 {
            assert!(Instant::now() < deadline, "the first line did not arrive");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            std::fs::read(&path)
                .unwrap()
                .ends_with(b"}\n{\"n\":\"first\"}\n")
        );
        let _ = child.kill();
        let _ = child.wait();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&home);
    }
}
