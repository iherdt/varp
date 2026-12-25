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

use super::keeper::{Look, Place, Seen};
use super::sessions::{self, Record};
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
/// line [`HISTORY_END`]; then every byte the file grows by, as it is ([`FOLLOW`]). A line
/// that is being written at that moment is waited for, for a second at most.
/// How long the file was when the history was cut is said where errors go, in a line
/// that begins with [`CUT`]: with it the copy can be taken up again later ([`RESUME`]).
/// Ends with status 43 when no id comes and 44 when the session has no file
/// there. (No single quote in here: it is sent inside a pair.)
const FEED: &str = r#"bare() { if command -v perl >/dev/null 2>&1; then perl -pe "s/[A-Za-z0-9+\/=]{200,}//g"; elif echo aaa | sed -E "s/a{2,}//" >/dev/null 2>&1; then LC_ALL=C sed -E "s/[A-Za-z0-9+\/=]{200,}//g"; else cat; fi; }; { @LIST@; echo; echo ==listed==; } >&2; read id || exit 43; [ -n "$id" ] || exit 43; f=$(ls -t "$HOME"/.claude/projects/*/"$id".jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; s=$(wc -c < "$f" | tr -d " "); i=0; while [ "$s" -gt 0 ] && [ $i -lt 20 ] && [ "$(tail -c +$s "$f" | head -c 1 | wc -l | tr -d " ")" != 1 ]; do sleep 0.05; i=$((i+1)); s=$(wc -c < "$f" | tr -d " "); done; echo "==cut==$s" >&2; start=1; if [ "$s" -gt @LIMIT@ ]; then l=$(tail -c +$((s - @LIMIT@ + 1)) "$f" | head -n 1 | wc -c | tr -d " "); start=$((s - @LIMIT@ + l + 1)); fi; n=$((s - start + 1)); if command -v perl >/dev/null 2>&1; then if [ "$n" -gt 0 ]; then tail -c +$start "$f" | head -c $n; fi | perl -ne "BEGIN{\$o=$((start - 1)); print \$o,qq(\\t{\"varp\":\"start\"}\\n)} \$l=length(\$_); if(index(\$_,q(\"uuid\":\"))>=0){s/(?:(?=iVBOR|\/9j\/)([A-Za-z0-9+\/]{6144}))?[A-Za-z0-9+\/=]{200,}/\$1/g; print \$o,qq(\\t),\$_} \$o+=\$l"; elif [ "$n" -gt 0 ]; then tail -c +$start "$f" | head -c $n | LC_ALL=C grep -F "\"uuid\":\"" | bare; fi; echo; echo "{\"varp\":\"history\"}"; @FOLLOW@"#;

/// In front of the length the far file had when its history was cut (see [`FEED`]).
const CUT: &str = "==cut==";

/// How a far file is followed from the byte `@FROM@` on (counted from 1): `tail` sends what
/// the file grows by. The input of the call is held open here for as long as the copy is
/// wanted. When it closes (the copy was let go, or the app ended in whatever way), the
/// `tail` over there is ended and the call with it: left alone it would wait for the next
/// line of a conversation that may never come, on a machine nobody looks at. The call
/// ends as well when the `tail` ends by itself. (No single quote in here: it is sent
/// inside a pair.)
const FOLLOW: &str = r#"exec 3<&0; tail -c +@FROM@ -f "$f" & t=$!; ( cat >/dev/null; kill $t 2>/dev/null ) <&3 >/dev/null 2>&1 & wait $t"#;

/// Takes the copy of the session `@ID@` up again: says [`RESUMED`] where errors go, as
/// the sign that the machine was reached and has the file, and then sends the file from
/// the byte `@FROM@` on as [`FEED`] does after the history. Status 44 when the session
/// has no file there. (No single quote in here: it is sent inside a pair.)
const RESUME: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; echo ==resumed== >&2; @FOLLOW@"#;
const RESUMED: &str = "==resumed==";

/// A call that ran this long before it stopped had a connection that stood: its stop is
/// the first of a new row.
const FEED_STEADY: Duration = Duration::from_secs(60);

/// How many seconds after each stop in a row the call is started again. After one stop
/// more the copy is given up: some three minutes without the far machine, with the time
/// each try waits for it.
const FEED_AGAIN: [u64; 7] = [2, 4, 8, 16, 32, 60, 60];

/// How far below [`FEED_MOST_BYTES`] a copy counts as full.
const FEED_FULL_SHORT: u64 = 1024 * 1024;

/// How much of the start of a copy is looked through for the end of its history: the
/// history is at most [`HISTORY_BYTES`] of the far file, with a place in front of each line.
const HISTORY_MOST_BYTES: u64 = 4 * HISTORY_BYTES;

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
/// Claude Code writes no line end after a record: `grep` puts one there, and it is one
/// process for however many records there are.
/// First the version of Claude Code installed there: its native installer links
/// `claude` to a file named by the version.
///
/// Last, between [`TMUX_SAYS`] and [`TMUX_END`], what the tmux servers of that user say
/// (the ones whose sockets are where tmux puts them): after a line [`TMUX_SERVER`] for each,
/// a line `c @window.%pane` for the pane each of its clients shows and a line
/// `p @window.%pane` for every pane it has. With that it is known whether somebody looks at
/// a session that runs in a tmux there (`Record::on_client`). A server is asked with its
/// socket named, never by what the environment says, and is given two seconds: one that
/// hangs must not keep the list from coming.
const LIST: &str = r##"echo "==claude==$(readlink "$HOME/.local/bin/claude" 2>/dev/null)"; grep -ah "" "$HOME"/.claude/sessions/*.json 2>/dev/null; echo ==running==; ps -axo pid=; echo ==tmux==; m=; for p in tmux /opt/homebrew/bin/tmux /usr/local/bin/tmux; do command -v "$p" >/dev/null 2>&1 && m=$p && break; done; d="${TMUX_TMPDIR:-/tmp}/tmux-$(id -u)"; [ -n "$m" ] && for x in $(ls "$d" 2>/dev/null); do [ -S "$d/$x" ] || continue; echo ==server==; "$m" -S "$d/$x" list-clients -F "c #{window_id}.#{pane_id}" ";" list-panes -a -F "p #{window_id}.#{pane_id}" </dev/null 2>/dev/null & y=$!; ( sleep 2; kill $y ) </dev/null >/dev/null 2>&1 & z=$!; wait $y 2>/dev/null; kill $z 2>/dev/null; wait $z 2>/dev/null; done; echo ==tmux-end=="##;

/// Around what the tmux servers of a far machine say in the answer to [`LIST`], and in front
/// of what each of them says.
const TMUX_SAYS: &str = "==tmux==";
const TMUX_END: &str = "==tmux-end==";
const TMUX_SERVER: &str = "==server==";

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
///
/// The call that fills it may stop while the copy is still wanted: the connection broke,
/// the far machine was restarted. Whoever holds the copy asks how the call stands now and
/// then ([`Feed::tend`]) and starts it again when that is due ([`Feed::resume`]); the
/// copy goes on where it stopped, so its reader notices nothing. Only a call that keeps
/// stopping is given up ([`Tend::Lost`]), and that is to be said, not passed over.
pub(super) struct Feed {
    child: Child,
    path: PathBuf,
    /// Where the call was told which session is wanted; held for as long as
    /// the call runs. The far side ends its part when this closes (see [`FOLLOW`]).
    input: Option<ChildStdin>,
    /// What the call said aside: the list of sessions, and where the history was cut
    /// ([`CUT`]).
    said: PathBuf,
    /// The machine and the session, for taking the call up again.
    route: Route,
    session: String,
    /// Where in the copy what followed the history begins, once it was looked up.
    follows_from: Option<u64>,
    /// When the call was started last, how often in a row it has stopped since it last
    /// ran for a while, and when it is started again.
    started: Instant,
    stops: u32,
    again: Option<Instant>,
}

/// How the call that fills a copy stands (see [`Feed::tend`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tend {
    /// It runs.
    Runs,
    /// It has stopped and is started again in a moment.
    Waits,
    /// It has stopped, and now is the time to start it again ([`Feed::resume`]).
    Due,
    /// It stopped too often in a row: the copy grows no more.
    Lost,
}

/// How often in a row the call has stopped, with the stop that was just seen. `ran` is how
/// long it ran this time.
fn stops_now(before: u32, ran: Duration) -> u32 {
    if ran >= FEED_STEADY {
        1
    } else {
        before.saturating_add(1)
    }
}

/// How long to wait before the call is started again after this many stops in a row.
/// `None` when it is given up.
fn wait_after(stops: u32) -> Option<Duration> {
    let at = (stops as usize).checked_sub(1)?;
    FEED_AGAIN.get(at).copied().map(Duration::from_secs)
}

/// Whether a copy of this length has reached what it may hold ([`FEED_MOST_BYTES`]; the last
/// piece that would not fit whole is not written, so it may stop a little short of that).
// The limit is in the system's own type, which is not `u64` everywhere.
#[allow(clippy::unnecessary_cast)]
fn is_full(length: u64) -> bool {
    length.saturating_add(FEED_FULL_SHORT) >= FEED_MOST_BYTES as u64
}

/// The length the far file had when its history was cut, in what a call said aside.
fn cut_said(said: &str) -> Option<u64> {
    said.lines()
        .find_map(|line| line.trim().strip_prefix(CUT)?.parse::<u64>().ok())
}

/// Where in a copy what followed the history begins: right after the line that ends it.
fn history_ends_at(path: &Path) -> Option<u64> {
    let mut start = Vec::new();
    File::open(path)
        .ok()?
        .take(HISTORY_MOST_BYTES)
        .read_to_end(&mut start)
        .ok()?;
    let at = start
        .windows(HISTORY_END.len())
        .position(|part| part == HISTORY_END)?;
    Some((at + HISTORY_END.len()) as u64)
}

/// The byte of the far file (counted from 1) that a copy goes on from: the file was `cut`
/// bytes long when its history was sent, and everything after `follows_from` in the copy,
/// which is `length` bytes long now, is what the file grew by since.
fn resume_from(cut: u64, follows_from: u64, length: u64) -> Option<u64> {
    let grown = length.checked_sub(follows_from)?;
    cut.checked_add(grown)?.checked_add(1)
}

fn resume_script(id: &str, from: u64) -> String {
    if !transcript::valid_id(id) {
        return "exit 64".to_owned();
    }
    RESUME
        .replace("@FOLLOW@", FOLLOW)
        .replace("@ID@", id)
        .replace("@FROM@", &from.to_string())
}

/// The file a call writes may not grow past [`FEED_MOST_BYTES`]: the system stops the call.
fn limited(call: &mut Command) {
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

/// Starts the call that goes on with a copy, over the connection `options` say, and waits
/// until the far machine has said that it is at it.
fn resume_with(
    route: &Route,
    script: &str,
    path: &Path,
    options: &[&str],
    timeout: Duration,
) -> Result<(Child, ChildStdin), Missing> {
    let copy = std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .map_err(|_| Missing::File)?;
    let (said, said_path) = temporary_file("list").map_err(|_| Missing::Machine)?;
    let options = [options, &["-o", "Compression=yes"]].concat();
    let mut call = ssh_with(route, script, &options);
    limited(&mut call);
    let spawned = call.stdin(Stdio::piped()).stdout(copy).stderr(said).spawn();
    let Ok(mut child) = spawned else {
        let _ = std::fs::remove_file(&said_path);
        return Err(Missing::Machine);
    };
    let at_it = || {
        std::fs::read(&said_path).is_ok_and(|said| String::from_utf8_lossy(&said).contains(RESUMED))
    };
    let deadline = Instant::now() + timeout;
    let stands = loop {
        if at_it() {
            break true;
        }
        if Instant::now() >= deadline || !matches!(child.try_wait(), Ok(None)) {
            // It may have said so right before.
            break at_it();
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = std::fs::remove_file(&said_path);
    let input = child.stdin.take();
    match (stands, input) {
        (true, Some(input)) => Ok((child, input)),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            Err(Missing::Machine)
        }
    }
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

    /// How the call that fills the copy stands. Asked now and then for as long as the
    /// copy is wanted; it answers at once.
    pub fn tend(&mut self) -> Tend {
        let now = Instant::now();
        if let Some(at) = self.again {
            return if now >= at { Tend::Due } else { Tend::Waits };
        }
        if matches!(self.child.try_wait(), Ok(None)) {
            return Tend::Runs;
        }
        // A copy that is full takes no more: the system ends every call that writes to it, each
        // time after it ran for a while, so by its stops alone it would be tried for ever.
        if std::fs::metadata(&self.path).is_ok_and(|copy| is_full(copy.len())) {
            return Tend::Lost;
        }
        self.stops = stops_now(self.stops, now.duration_since(self.started));
        match wait_after(self.stops) {
            Some(wait) => {
                log::info!(
                    "the copy of a far conversation stopped ({} in a row): it is taken up again in {} s",
                    self.stops,
                    wait.as_secs()
                );
                self.again = Some(now + wait);
                Tend::Waits
            }
            None => Tend::Lost,
        }
    }

    /// Starts the call again when that is [`Tend::Due`]: what the far file has grown by
    /// since is added to the same copy. Waits for the far machine, so it is not for the
    /// app's own thread, nor for where something is held that others wait for. When it
    /// does not work the call stays stopped, and [`Feed::tend`] counts one more stop.
    pub fn resume(&mut self) {
        self.again = None;
        self.started = Instant::now();
        match self.resumed() {
            Ok((child, input)) => {
                self.input = Some(input);
                let mut before = std::mem::replace(&mut self.child, child);
                let _ = before.kill();
                let _ = before.wait();
            }
            Err(missing) => {
                log::info!("the copy of a far conversation was not taken up again: {missing:?}");
            }
        }
    }

    fn resumed(&mut self) -> Result<(Child, ChildStdin), Missing> {
        let cut = std::fs::read(&self.said)
            .ok()
            .and_then(|said| cut_said(&String::from_utf8_lossy(&said)))
            .ok_or(Missing::File)?;
        let follows_from = match self.follows_from {
            Some(at) => at,
            None => {
                let at = history_ends_at(&self.path).ok_or(Missing::File)?;
                self.follows_from = Some(at);
                at
            }
        };
        let (route, path, session) = (&self.route, &self.path, &self.session);
        reach(route, false, |options, timeout| {
            // Worked out for each try, when the call before has ended and is waited for: what
            // that one still added is in the copy, and is not asked for again.
            let length = std::fs::metadata(path).map_err(|_| Missing::File)?.len();
            let from = resume_from(cut, follows_from, length).ok_or(Missing::File)?;
            resume_with(route, &resume_script(session, from), path, options, timeout)
        })
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        // The input closes first: on that the far side ends what it runs for this copy.
        self.input = None;
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.said);
    }
}

/// Where the pane whose shell is `shell` is connected to, if `ssh` or `mosh`
/// runs in what it shows.
pub(super) fn route(look: &Look, shell: u32, seen: &Seen) -> Option<Route> {
    connection(look, shell, seen).map(|(route, _)| route)
}

/// As [`route`], with the process that connects the pane: for as long as that one runs, the
/// pane is connected the same way.
pub(super) fn connection(look: &Look, shell: u32, seen: &Seen) -> Option<(Route, u32)> {
    let find = |place: &Place| connection_in(place, look);
    look.find(shell, seen, find, |_| false)
        .map(|(found, _)| found)
}

fn connection_in(place: &Place, look: &Look) -> Option<(Route, u32)> {
    let named = |wanted: &str| look.program_in(place, |pid| look.is_program(pid, &[wanted]));
    // mosh first: its own ssh is gone once the connection stands, and an ssh
    // next to it would be something else.
    if let Some(pid) = named("mosh-client") {
        return Some((mosh_route(&look.args(pid)?)?, pid));
    }
    let pid = named("ssh")?;
    Some((ssh_route(&look.args(pid)?)?, pid))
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
    // It goes to the far shell inside single quotes. No script of this module holds one;
    // should one get here all the same, nothing is run there.
    let script = if script.contains('\'') {
        log::warn!("a script for another machine was not run: it holds a quote");
        "exit 64"
    } else {
        script
    };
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
    let (records, rest) = listing.split_once(RUNNING).unwrap_or((listing, ""));
    let (running, tmux) = match rest.split_once(TMUX_SAYS) {
        Some((running, tmux)) => (running, Some(tmux)),
        None => (rest, None),
    };
    let servers = tmux.and_then(tmux_servers);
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
        // A conversation that went on in the background has another record, of the same name.
        .filter(|record: &Record| running.contains(&record.pid) && record.is_live())
        .map(|mut record| {
            record.update = sessions::newer(&record.version, &installed);
            record.on_client = servers
                .as_deref()
                .and_then(|servers| on_client(&record.tmux, servers));
            record
        })
        .collect()
}

/// A tmux server of a far machine: the panes it has, and the panes its clients show, each as
/// `@window.%pane`.
type TmuxServer<'a> = (HashSet<&'a str>, HashSet<&'a str>);

/// What the tmux servers said in the answer to [`LIST`] (the part after [`TMUX_SAYS`]). `None`
/// when that part is not whole: then nothing is known about them.
fn tmux_servers(said: &str) -> Option<Vec<TmuxServer<'_>>> {
    let (said, _) = said.split_once(TMUX_END)?;
    let mut servers: Vec<TmuxServer<'_>> = Vec::new();
    for line in said.lines().map(str::trim) {
        if line == TMUX_SERVER {
            servers.push((HashSet::new(), HashSet::new()));
            continue;
        }
        let Some((panes, shown)) = servers.last_mut() else {
            continue;
        };
        if let Some(pane) = line.strip_prefix("p ") {
            panes.insert(pane);
        } else if let Some(pane) = line.strip_prefix("c ") {
            shown.insert(pane);
        }
    }
    Some(servers)
}

/// Whether a client shows the pane a record names (`session:@window.%pane`; the ids say which
/// one it is, a session may have got another name since). `None` when the record names none, or
/// no server that answered has that pane: then it is not known. A server that has the pane and
/// no client on it says that nobody looks at it.
fn on_client(tmux: &str, servers: &[TmuxServer<'_>]) -> Option<bool> {
    let pane = tmux
        .rsplit(':')
        .next()
        .filter(|pane| pane.starts_with('@') && pane.contains(".%"))?;
    let mut has = servers
        .iter()
        .filter(|(panes, _)| panes.contains(pane))
        .peekable();
    has.peek()?;
    Some(has.any(|(_, shown)| shown.contains(pane)))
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

/// How long it is kept in mind that a far machine did not answer. Whoever looks
/// again within that time does not wait for it: it is asked again meanwhile,
/// once for all who look, when [`SESSIONS_AWAY`] is over.
const SESSIONS_AWAY_KNOWN: Duration = Duration::from_secs(120);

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
/// while a thread asks for the new one. That the machine does not answer is
/// known in the same way, for [`SESSIONS_AWAY_KNOWN`]: only the first look
/// after a pause waits for it.
pub(super) fn sessions(route: &Route) -> Option<Vec<Record>> {
    sessions_by(route, list_sessions)
}

/// As [`sessions`], with what asks the machine.
fn sessions_by(
    route: &Route,
    ask: impl FnOnce(&Route) -> Option<Vec<Record>> + Send + 'static,
) -> Option<Vec<Record>> {
    if let Ok(mut known) = KNOWN_SESSIONS.lock() {
        known.retain(|(_, at, records, asking)| {
            *asking
                || at.elapsed()
                    < if records.is_some() {
                        SESSIONS_STALE
                    } else {
                        SESSIONS_AWAY_KNOWN
                    }
        });
        if let Some(entry) = known.iter_mut().find(|(at, _, _, _)| at == route) {
            let stale = entry.1.elapsed() >= fresh_for(entry.2.is_some());
            if stale && !entry.3 {
                entry.3 = true;
                let route = route.clone();
                let refresh = std::thread::Builder::new()
                    .name("far-sessions".into())
                    .spawn(move || {
                        // Whatever happens in here, the route is not left marked as
                        // being asked for: the next look asks again.
                        let _done = Asked(route.clone());
                        let records = ask(&route);
                        if let Ok(mut known) = KNOWN_SESSIONS.lock() {
                            known.retain(|(at, _, _, _)| *at != route);
                            known.push((route, Instant::now(), records, false));
                        }
                    });
                if refresh.is_err() {
                    entry.3 = false;
                }
            }
            return entry.2.clone();
        }
    }
    let records = ask(route);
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
/// again at the earliest after [`NAMED_FRESH`], and only when the machine
/// `answers`: one that has just not given its list of sessions would be waited
/// for a second time. What it said before is given all the same.
pub(super) fn named(route: &Route, answers: bool) -> Option<Vec<(String, u64)>> {
    named_by(route, answers, list_named)
}

/// As [`named`], with what asks the machine.
fn named_by(
    route: &Route,
    answers: bool,
    ask: impl FnOnce(&Route) -> Option<Vec<(String, u64)>>,
) -> Option<Vec<(String, u64)>> {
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
    if !answers {
        return None;
    }
    let found = ask(route);
    if let Ok(mut known) = KNOWN.lock() {
        known.push((route.clone(), Instant::now(), found.clone()));
    }
    found
}

fn list_named(route: &Route) -> Option<Vec<(String, u64)>> {
    reach(route, false, |options, timeout| {
        printed(ssh_with(route, NAMED, options), timeout.max(NAMED_TIMEOUT)).ok_or(Missing::Machine)
    })
    .ok()
    .and_then(|printed| named_found(&printed))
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
const PICTURE: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; for n in 64000000 4000000000; do tail -c $n "$f" | LC_ALL=C grep -F -e "@ITEM@" | LC_ALL=C grep -F "\"base64\"" | LC_ALL=C grep -v "^{\"type\":\"api-request" | tail -n 3 | grep . && exit 0; done; exit 0"#;

/// The same for the step `@ITEM@`: its call and what came back, without the data of pictures.
const STEP: &str = r#"f=$(ls -t "$HOME"/.claude/projects/*/@ID@.jsonl 2>/dev/null | head -n 1); [ -n "$f" ] || exit 44; bare() { if command -v perl >/dev/null 2>&1; then perl -pe "s/[A-Za-z0-9+\/=]{4000,}//g"; else cat; fi; }; for n in 64000000 4000000000; do tail -c $n "$f" | LC_ALL=C grep -F -e "@ITEM@" | LC_ALL=C grep -F "\"message\"" | LC_ALL=C grep -v "^{\"type\":\"api-request" | tail -n 6 | bare | grep . && exit 0; done; exit 0"#;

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
        .replace("@FOLLOW@", &FOLLOW.replace("@FROM@", "$((s + 1))"))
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

/// Which of a far machine's running sessions a copy is wanted of.
#[derive(Debug, Clone, Copy)]
enum Wanted<'a> {
    /// The one with this name.
    Named(&'a str),
    /// The one with this id.
    Session(&'a str),
}

/// The id of the wanted session, when the far machine's list has exactly that one.
fn wanted_session(listing: &str, wanted: Wanted<'_>) -> Option<String> {
    let id = match wanted {
        Wanted::Named(name) => {
            let mut found = named_sessions(listing, name).into_iter();
            match (found.next(), found.next()) {
                (Some(id), None) => id,
                _ => return None,
            }
        }
        Wanted::Session(id) => {
            let mut all = running(listing).into_iter();
            all.find(|record| record.session == id)?.session
        }
    };
    transcript::valid_id(&id).then_some(id)
}

/// Finds the one running session called `name` on the far machine, starts
/// the copy of its file and waits until its history is here. Answers the
/// session's id with the copy.
pub(super) fn open(route: &Route, name: &str) -> Result<(String, Feed), Missing> {
    let wanted = Wanted::Named(name);
    reach(route, true, |options, timeout| {
        open_with(route, wanted, options, timeout)
    })
}

/// As [`open`], for the running session with this id: of a pane whose session is known from
/// before, while its name cannot be read off the screen.
pub(super) fn open_session(route: &Route, id: &str) -> Result<(String, Feed), Missing> {
    let wanted = Wanted::Session(id);
    reach(route, true, |options, timeout| {
        open_with(route, wanted, options, timeout)
    })
}

fn open_with(
    route: &Route,
    wanted: Wanted<'_>,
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
    limited(&mut call);
    let child = match call.stdin(Stdio::piped()).stdout(file).stderr(list).spawn() {
        Ok(child) => child,
        Err(_) => {
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(&list_path);
            return Err(Missing::Machine);
        }
    };
    // From here on the copy and what the call says aside go when the feed goes.
    let mut feed = Feed {
        child,
        path,
        input: None,
        said: list_path.clone(),
        route: route.clone(),
        session: String::new(),
        follows_from: None,
        started: Instant::now(),
        stops: 0,
        again: None,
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
    let listing = listing.ok_or(Missing::Machine)?;
    let id = wanted_session(&listing, wanted).ok_or(Missing::Session)?;
    let mut input = feed.child.stdin.take().ok_or(Missing::Machine)?;
    writeln!(input, "{id}")
        .and_then(|()| input.flush())
        .map_err(|_| Missing::Machine)?;
    feed.input = Some(input);
    feed.session = id.clone();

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
            "\"customTitle\":\"ASPEN\"\n",
            "\"timestamp\":\"2026-12-16T11:00:00.000Z\"\n",
            "==file==\n",
            "\"timestamp\":\"2026-12-16T09:00:00.000Z\"\n",
            "==file==\n",
            "\"customTitle\":\"NO TIME\"\n",
            "==file==\n",
            "\"customTitle\":\"CEDAR\"\n",
            "\"timestamp\":\"2026-12-16T10:00:00.000Z\"\n",
            "==named==\n",
        );
        assert_eq!(
            named_found(printed),
            Some(vec![
                ("ASPEN".to_owned(), 1_797_418_800_000),
                ("CEDAR".to_owned(), 1_797_415_200_000),
            ])
        );
        // An answer that was cut off is none.
        assert_eq!(named_found("==file==\n\"customTitle\":\"ASPEN\"\n"), None);
        assert_eq!(named_found("==named==\n"), Some(Vec::new()));
        assert!(!NAMED.contains('\''));
    }

    /// A machine that is known to be away holds nobody up: who looks hears at once that it does
    /// not answer, and it is asked again meanwhile, once for all of them.
    #[test]
    fn a_machine_that_is_away_is_asked_again_while_nobody_waits() {
        use std::sync::{Arc, mpsc};

        let route = Route(vec!["fern.invalid".to_owned()]);
        // It was asked so many seconds ago, and did not answer.
        let away_for = |seconds: u64| {
            let since = Instant::now().checked_sub(Duration::from_secs(seconds));
            let mut known = KNOWN_SESSIONS.lock().unwrap();
            known.retain(|(at, _, _, _)| *at != route);
            known.push((route.clone(), since.unwrap(), None, false));
        };
        let asked = Arc::new(AtomicU64::new(0));
        let (let_go, held) = mpsc::channel::<()>();
        let held = Arc::new(Mutex::new(held));
        // By now it would answer, as soon as it is let go.
        let look = || {
            let (asked, held) = (asked.clone(), held.clone());
            sessions_by(&route, move |_| {
                asked.fetch_add(1, Ordering::Relaxed);
                let _ = held.lock().unwrap().recv_timeout(Duration::from_secs(10));
                Some(Vec::new())
            })
        };

        // It is left alone for a while.
        away_for(5);
        assert_eq!(look(), None);
        assert_eq!(asked.load(Ordering::Relaxed), 0);
        // Then it is asked, and nobody waits for that.
        away_for(31);
        assert_eq!(look(), None);
        assert_eq!(look(), None);
        let_go.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while look().is_none() {
            assert!(Instant::now() < deadline, "its answer did not come");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(asked.load(Ordering::Relaxed), 1);
        // Nobody has looked for longer than that is kept in mind: the first who does waits.
        away_for(121);
        let_go.send(()).unwrap();
        assert_eq!(look(), Some(Vec::new()));
        assert_eq!(asked.load(Ordering::Relaxed), 2);
        let mut known = KNOWN_SESSIONS.lock().unwrap();
        known.retain(|(at, _, _, _)| *at != route);
    }

    /// The names are asked for over the same road, which leads nowhere just then.
    #[test]
    fn a_machine_that_did_not_give_its_list_is_not_asked_for_names() {
        let route = Route(vec!["pine.invalid".to_owned()]);
        let names = Some(vec![("PINE".to_owned(), 1_797_418_800_000)]);
        let said = names.clone();
        assert_eq!(named_by(&route, false, |_| unreachable!("asked")), None);
        assert_eq!(named_by(&route, true, |_| said), names);
        // What it said is known from then on, whether it answers or not.
        assert_eq!(named_by(&route, false, |_| unreachable!("asked")), names);
        assert_eq!(named_by(&route, true, |_| unreachable!("asked")), names);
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
        let look = Look::written(
            "200 100 Ss ttys001 -zsh
            210 200 S+ ttys001 /opt/homebrew/bin/mosh-client
            300 100 Ss ttys002 -zsh
            310 300 S+ ttys002 /usr/bin/ssh
            400 100 Ss ttys003 -zsh
            410 400 S+ ttys003 vim",
            Vec::new(),
        )
        .with_args(&[
            (
                210,
                "mosh-client -# me@mini -- tmux attach | 10.0.0.2 60001",
            ),
            (310, "ssh -p 2222 other"),
        ]);
        let route = |shell| route(&look, shell, &Seen::default());
        assert_eq!(route(200), route_of(&["me@mini"]));
        assert_eq!(route(300), route_of(&["-p", "2222", "other"]));
        assert_eq!(route(400), None);
    }

    #[test]
    fn a_far_conversation_that_went_to_the_background_is_found() {
        let id = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let listing = format!(
            "{{\"pid\":10,\"sessionId\":\"old\",\"name\":\"WORK\",\"parkedJobId\":\"4371551c\"}}\n\
             {{\"pid\":11,\"sessionId\":\"{id}\",\"name\":\"WORK\",\"kind\":\"bg\",\"jobId\":\"4371551c\"}}\n\
             {RUNNING}\n10\n11\n"
        );
        assert_eq!(named_sessions(&listing, "WORK"), [id]);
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
        assert!(!resume_script("0cf8fd38-3e6b-49d2-a58f-d901af602c29", 12).contains('\''));
        // Every part of a script is filled in, and an id that is none is not sent.
        assert!(!feed_script().contains('@'));
        assert!(!resume_script("0cf8fd38-3e6b-49d2-a58f-d901af602c29", 12).contains('@'));
        assert_eq!(resume_script("x; rm -rf ~", 12), "exit 64");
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
            // No tmux of this machine is asked by a test: no socket is found in there.
            .env("TMUX_TMPDIR", home)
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
        let deadline = Instant::now() + Duration::from_secs(60);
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
                // (Other tests of the app change the path of this process for a while.)
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            page_lines(&printed(call, Duration::from_secs(60)).unwrap()).unwrap()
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

    /// A call that stops is started again a few times, each time later; one that ran for
    /// a while before it stopped begins a new row.
    #[test]
    fn a_copy_that_stops_is_taken_up_again_a_few_times() {
        let soon = Duration::from_secs(3);
        assert_eq!(stops_now(0, soon), 1);
        assert_eq!(stops_now(4, soon), 5);
        assert_eq!(stops_now(4, FEED_STEADY), 1);
        assert_eq!(stops_now(u32::MAX, soon), u32::MAX);

        assert_eq!(wait_after(1), Some(Duration::from_secs(2)));
        assert_eq!(wait_after(2), Some(Duration::from_secs(4)));
        assert_eq!(wait_after(7), Some(Duration::from_secs(60)));
        // Given up, and that stays so.
        assert_eq!(wait_after(8), None);
        assert_eq!(wait_after(u32::MAX), None);
        // Never asked for a call that has not stopped.
        assert_eq!(wait_after(0), None);
        // Each wait is at least as long as the one before.
        let waits: Vec<Duration> = (1..=7).filter_map(wait_after).collect();
        assert_eq!(waits.len(), 7);
        assert!(waits.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    /// Where a copy goes on: after the bytes of the far file it already has.
    #[test]
    fn where_a_copy_goes_on() {
        use std::io::Write as _;

        // What the call says aside: the list, then where the history was cut.
        let said = "{\"pid\":10,\"sessionId\":\"s\",\"name\":\"FERN\"}\n==running==\n10\n\n==listed==\n==cut==4096\n";
        assert_eq!(cut_said(said), Some(4096));
        assert_eq!(cut_said("==listed==\n"), None);
        assert_eq!(cut_said("==cut==\n"), None);
        assert_eq!(cut_said("==cut==many\n"), None);

        // The far file was 4096 bytes long when the history was sent. The copy holds 200
        // bytes of history and its end, and 30 bytes that came after: byte 4127 is next.
        assert_eq!(resume_from(4096, 200, 230), Some(4127));
        assert_eq!(resume_from(4096, 200, 200), Some(4097));
        assert_eq!(resume_from(0, 20, 20), Some(1));
        // A copy shorter than its own history is none to go on with.
        assert_eq!(resume_from(4096, 200, 100), None);

        // The end of the history in a copy, found once it is there.
        let (mut copy, path) = temporary_file("test-ends").unwrap();
        copy.write_all(b"0\t{\"varp\":\"start\"}\n10\t{\"uuid\":\"u\"}\n")
            .unwrap();
        copy.flush().unwrap();
        assert_eq!(history_ends_at(&path), None);
        let before = std::fs::metadata(&path).unwrap().len();
        copy.write_all(HISTORY_END).unwrap();
        copy.write_all(b"{\"n\":\"new\"}\n").unwrap();
        copy.flush().unwrap();
        assert_eq!(
            history_ends_at(&path),
            Some(before + HISTORY_END.len() as u64)
        );
        let _ = std::fs::remove_file(&path);
        assert_eq!(history_ends_at(&path), None);
    }

    /// The scripts themselves, run by this machine's own shell: the feed says where it cut
    /// the history, a copy that stopped goes on from the right byte, and both end what
    /// they run as soon as their input closes (the app let go of the copy, or ended).
    #[test]
    fn a_copy_goes_on_where_it_stopped_and_ends_with_its_input() {
        use std::io::Write as _;

        let home = std::env::temp_dir().join(format!("varp-far-resume-{}", std::process::id()));
        let project = home.join(".claude").join("projects").join("p");
        std::fs::create_dir_all(&project).unwrap();
        let id = "2cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let mut written = std::fs::File::create(project.join(format!("{id}.jsonl"))).unwrap();
        written.write_all(b"{\"uuid\":\"u\",\"n\":1}\n").unwrap();
        written.flush().unwrap();
        fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        fn ended(child: &mut Child) -> bool {
            !matches!(child.try_wait(), Ok(None))
        }

        // The feed: the history, and aside the length the file had then.
        let (out, path) = temporary_file("test").unwrap();
        let (list, list_path) = temporary_file("test-list").unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &feed_script()])
            .env("HOME", &home)
            // No tmux of this machine is asked by a test: no socket is found in there.
            .env("TMUX_TMPDIR", &home)
            .stdin(Stdio::piped())
            .stdout(out)
            .stderr(list)
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{id}").unwrap();
        input.flush().unwrap();
        let mut seen = 0;
        wait_for("the history did not arrive", || {
            history_here(&path, &mut seen)
        });
        wait_for("the feed did not say where it cut the history", || {
            cut_said(&std::fs::read_to_string(&list_path).unwrap_or_default()).is_some()
        });
        let cut = cut_said(&std::fs::read_to_string(&list_path).unwrap()).unwrap();
        assert_eq!(cut, 19);
        let follows_from = history_ends_at(&path).unwrap();
        assert_eq!(follows_from, std::fs::metadata(&path).unwrap().len());
        written.write_all(b"{\"n\":2}\n").unwrap();
        written.flush().unwrap();
        wait_for("the new line did not arrive", || {
            std::fs::metadata(&path).unwrap().len() == follows_from + 8
        });
        // The input closes: the call ends by itself, and with it the `tail` it ran.
        assert!(!ended(&mut child));
        drop(input);
        wait_for("the feed went on without its input", || ended(&mut child));
        let _ = child.wait();

        // Meanwhile the far file grew. The copy goes on after what it has.
        written.write_all(b"{\"n\":3}\n").unwrap();
        written.flush().unwrap();
        let length = std::fs::metadata(&path).unwrap().len();
        let from = resume_from(cut, follows_from, length).unwrap();
        // 19 bytes of history, 8 that followed, and the next one.
        assert_eq!(from, 28);
        let copy = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let (said, said_path) = temporary_file("test-list").unwrap();
        let mut child = Command::new("/bin/sh")
            .args(["-c", &resume_script(id, from)])
            .env("HOME", &home)
            .stdin(Stdio::piped())
            .stdout(copy)
            .stderr(said)
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        wait_for("the call did not say that it goes on", || {
            std::fs::read_to_string(&said_path)
                .unwrap_or_default()
                .contains(RESUMED)
        });
        wait_for("what was missed did not arrive", || {
            std::fs::metadata(&path).unwrap().len() == length + 8
        });
        written.write_all(b"{\"n\":4}\n").unwrap();
        written.flush().unwrap();
        wait_for("the next line did not arrive", || {
            std::fs::metadata(&path).unwrap().len() == length + 16
        });
        // Nothing twice, nothing left out.
        let copy = std::fs::read(&path).unwrap();
        assert!(copy.ends_with(b"{\"varp\":\"history\"}\n{\"n\":2}\n{\"n\":3}\n{\"n\":4}\n"));
        drop(input);
        wait_for("the call went on without its input", || ended(&mut child));
        let _ = child.wait();

        // A session without a file there: status 44, and nothing said.
        let gone = "3cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let status = Command::new("/bin/sh")
            .args(["-c", &resume_script(gone, 1)])
            .env("HOME", &home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(44));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&list_path);
        let _ = std::fs::remove_file(&said_path);
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A copy that has reached what it may hold is given up: no call can add to it.
    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn a_copy_that_is_full_is_given_up() {
        let most = FEED_MOST_BYTES as u64;
        assert!(!is_full(0));
        assert!(!is_full(HISTORY_BYTES));
        assert!(!is_full(most - FEED_FULL_SHORT - 1));
        // The last piece did not fit whole: a little short of the limit is full too.
        assert!(is_full(most - 4096));
        assert!(is_full(most));
        assert!(is_full(u64::MAX));
    }

    /// What the tmux servers of a far machine say goes into the records of its sessions.
    #[test]
    fn a_far_session_in_tmux_says_whether_a_client_shows_it() {
        let listing = format!(
            "{{\"pid\":10,\"sessionId\":\"a\",\"name\":\"FERN\",\"tmux\":\"FERN:@1.%1\"}}\n\
             {{\"pid\":11,\"sessionId\":\"b\",\"name\":\"PINE\",\"tmux\":\"PINE:@2.%4\"}}\n\
             {{\"pid\":12,\"sessionId\":\"c\",\"name\":\"MAPLE\"}}\n\
             {{\"pid\":13,\"sessionId\":\"d\",\"name\":\"OAK\",\"tmux\":\"OAK:@8.%9\"}}\n\
             {RUNNING}\n10\n11\n12\n13\n\
             {TMUX_SAYS}\n{TMUX_SERVER}\nc @1.%1\np @1.%1\np @2.%4\n{TMUX_SERVER}\n{TMUX_END}\n"
        );
        let shown = |listing: &str| {
            running(listing)
                .into_iter()
                .map(|record| (record.name, record.on_client))
                .collect::<Vec<_>>()
        };
        let all = |on_client: [Option<bool>; 4]| {
            ["FERN", "PINE", "MAPLE", "OAK"]
                .into_iter()
                .map(str::to_owned)
                .zip(on_client)
                .collect::<Vec<_>>()
        };
        // A client shows FERN, none shows PINE; MAPLE runs in no tmux, and no server that
        // answered has the pane of OAK (its server hangs, or its socket is elsewhere).
        assert_eq!(shown(&listing), all([Some(true), Some(false), None, None]));
        // An answer that ends early, or a machine that says nothing about tmux: not known.
        assert_eq!(shown(&listing.replace(TMUX_END, "")), all([None; 4]));
        let (before, _) = listing.split_once(TMUX_SAYS).unwrap();
        assert_eq!(shown(before), all([None; 4]));

        // Two servers may count their panes alike: one that has the pane and shows it is
        // enough, one that does not have it says nothing.
        let said = format!(
            "{TMUX_SERVER}\np @1.%1\n{TMUX_SERVER}\nc @1.%1\np @1.%1\n{TMUX_SERVER}\n{TMUX_END}"
        );
        let servers = tmux_servers(&said).unwrap();
        assert_eq!(servers.len(), 3);
        assert_eq!(on_client("FERN:@1.%1", &servers), Some(true));
        assert_eq!(on_client("FERN:@1.%2", &servers), None);
        assert_eq!(on_client("FERN", &servers), None);
        assert_eq!(on_client("", &servers), None);
    }

    /// The list itself, run by this machine's own shell with a stand-in for tmux and a socket
    /// made for the test: never the real program, and never a server of this machine (a server
    /// is only ever asked by its socket, and the sockets are looked for in the test's folder).
    #[test]
    fn the_list_asks_the_tmux_servers_what_their_clients_show() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = std::env::temp_dir().join(format!("vt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // SAFETY: getuid cannot fail.
        let sockets = home.join(format!("tmux-{}", unsafe { libc::getuid() }));
        std::fs::create_dir_all(&sockets).unwrap();
        let _server = std::os::unix::net::UnixListener::bind(sockets.join("default")).unwrap();
        // What is no socket is no server.
        std::fs::write(sockets.join("note"), "").unwrap();
        let stand_in = bin.join("tmux");
        std::fs::write(
            &stand_in,
            "#!/bin/sh\n[ \"$1\" = -S ] || exit 9\nprintf \"c @1.%%1\\nc @3.%%7\\np @1.%%1\\np @2.%%4\\np @3.%%7\\n\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Two records as Claude Code writes them, without a line end.
        let sessions = home.join(".claude").join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let folders = [("FERN", "/home/me/my code"), ("PINE", "/home/me/a\\b")];
        for (name, cwd) in folders {
            let pid = std::process::id();
            let record =
                serde_json::json!({"pid": pid, "sessionId": name, "name": name, "cwd": cwd});
            std::fs::write(sessions.join(format!("{name}.json")), record.to_string()).unwrap();
        }
        let mut call = Command::new("/bin/sh");
        call.args(["-c", LIST])
            .env("HOME", &home)
            .env("TMUX_TMPDIR", &home)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let listing = printed(call, Duration::from_secs(10)).expect("the list");
        let found = running(&listing);
        let found: Vec<(&str, &str)> = found
            .iter()
            .map(|record| (record.name.as_str(), record.cwd.as_str()))
            .collect();
        assert_eq!(found, folders);
        let (_, said) = listing.split_once(TMUX_SAYS).expect("what tmux says");
        let servers = tmux_servers(said).expect("all of it");
        assert_eq!(servers.len(), 1);
        assert_eq!(on_client("FERN:@3.%7", &servers), Some(true));
        assert_eq!(on_client("PINE:@2.%4", &servers), Some(false));
        assert_eq!(on_client("MAPLE:@9.%9", &servers), None);

        // No socket there: nothing is asked, and the answer is whole all the same. So it is
        // where no session has ever run.
        let empty = home.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let mut call = Command::new("/bin/sh");
        call.args(["-c", LIST])
            .env("HOME", &empty)
            .env("TMUX_TMPDIR", &empty)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        let listing = printed(call, Duration::from_secs(10)).expect("the list");
        assert!(running(&listing).is_empty());
        let (_, said) = listing.split_once(TMUX_SAYS).expect("what tmux says");
        assert_eq!(tmux_servers(said).map(|servers| servers.len()), Some(0));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A session is asked for by its name, or by its id when it is known from before.
    #[test]
    fn the_wanted_session_of_a_far_machine() {
        let fern = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let pine = "1cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let twin = "2cf8fd38-3e6b-49d2-a58f-d901af602c29";
        let listing = format!(
            "{{\"pid\":10,\"sessionId\":\"{fern}\",\"name\":\"FERN\"}}\n\
             {{\"pid\":11,\"sessionId\":\"{pine}\",\"name\":\"PINE\"}}\n\
             {{\"pid\":12,\"sessionId\":\"{twin}\",\"name\":\"PINE\"}}\n\
             {{\"pid\":13,\"sessionId\":\"3cf8fd38-3e6b-49d2-a58f-d901af602c29\",\"name\":\"MAPLE\"}}\n\
             {RUNNING}\n10\n11\n12\n"
        );
        let wanted = |wanted| wanted_session(&listing, wanted);
        assert_eq!(wanted(Wanted::Named("FERN")), Some(fern.to_owned()));
        // Two of a name: the name does not say which, the id does.
        assert_eq!(wanted(Wanted::Named("PINE")), None);
        assert_eq!(wanted(Wanted::Session(twin)), Some(twin.to_owned()));
        // One that does not run is not found, by name or by id.
        assert_eq!(wanted(Wanted::Named("MAPLE")), None);
        assert_eq!(
            wanted(Wanted::Session("3cf8fd38-3e6b-49d2-a58f-d901af602c29")),
            None
        );
    }
}
