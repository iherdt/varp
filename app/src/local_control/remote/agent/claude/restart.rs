//! Starts a session again, which is how it gets a version of Claude Code that was installed since
//! it began: the program is ended and the same conversation resumed.
//!
//! How it comes back is settled before it is ended, or it is left as it is:
//!
//! 1. In tmux, in a pane with a command of its own (`zsh -ic "work api"`): tmux runs that command
//!    again, when it is known to bring back this very conversation.
//! 2. In tmux, in a pane that `claude` itself was started in: tmux runs `claude --resume` there.
//! 3. In a window of screen that `claude` itself was started in: screen runs `claude --resume`
//!    there. (On this computer.)
//! 4. At a shell, in tmux and screen or not: `claude --resume` is typed at its prompt.
//!
//! What is done outside the pane is done by small scripts, the same ones on this computer and on
//! the one the pane is connected to. No single quote may stand in them (see `far::ssh_with`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::super::super::keeper::Look;
use super::super::super::keeper::screen::{Window, is_crowded, window_of};
use super::super::super::sessions::Record;
use super::super::super::{OpError, far, transcript};
use super::super::screen::{Pane, Question, Screen};
use super::{Found, Place, act, model_name};

// Every script is sent as one line (`script` joins them): each line ends as a shell wants it.

/// How the session's process and its pane stand, before anything is done.
const LOOK: &str = r##"
    p=@PID@; t="@PANE@"; id=@ID@; c="${VARP_CLAUDE_DIR:-$HOME/.claude}";
    kill -0 $p 2>/dev/null || { echo state=gone; exit 0; };
    up() { ps -o ppid= -p "$1" 2>/dev/null | tr -d " "; };
    v=$({ tr "\0" "\n" < /proc/$p/environ || ps eww -o command= -p $p | tr " " "\n"; } 2>/dev/null
        | sed -n "s/^TMUX=//p" | head -n 1);
    s=${v%%,*}; r=${v#*,}; r=${r%%,*}; b=;
    for x in "$(ps -o comm= -p "${r:-0}" 2>/dev/null)" "$(command -v tmux 2>/dev/null)"
        "$HOME/.local/bin/tmux" /opt/homebrew/bin/tmux /usr/local/bin/tmux /opt/local/bin/tmux /usr/bin/tmux;
    do case "$x" in /*) [ -x "$x" ] && { b=$x; break; };; esac; done;
    ask() { "$b" -S "$s" display-message -p -t "$t" "$1" 2>/dev/null; };
    root=; [ -n "$t" ] && [ -n "$s" ] && [ -n "$b" ] && root=$(ask "#{pane_pid}");
    q=$p; in=;
    while [ "${q:-0}" -gt 1 ]; do
        [ "$q" = "$root" ] && in=1;
        case "$(ps -o tty= -p "$q" 2>/dev/null)" in *[0-9]*) q=$(up "$q");; *) break;; esac;
    done;
    u=$(up $p);
    echo "args=$(ps -o args= -p $p | tr "\n" " ")";
    echo "parent=$u";
    echo "above=$(ps -o args= -p "${u:-0}" | tr "\n" " ")";
    for f in "$c"/sessions/*.json; do
        grep -qs "\"sessionId\":\"$id\"" "$f" || continue;
        n=${f##*/}; n=${n%.json};
        [ "$n" != $p ] && kill -0 "$n" 2>/dev/null && echo "other=$n";
    done;
    if [ -n "$in" ]; then
        w=$({ tr "\0" "\n" < /proc/$p/environ | sed -n "s/^PATH=//p" | head -n 1; } 2>/dev/null);
        [ -n "$w" ] || w=$(ps eww -o command= -p $p 2>/dev/null | sed -n "s/.* PATH=//p"
            | sed "s/ [A-Za-z_][A-Za-z0-9_]*=.*//");
        [ -n "$w" ] || w=$("$b" -S "$s" show-environment -g PATH 2>/dev/null | sed -n "s/^PATH=//p");
        echo "path=$w";
        echo "tmux=$b"; echo "socket=$s"; echo "root=$root";
        echo "start=$(ask "#{pane_start_command}" | tr "\n" " ")";
    fi;
    echo state=runs
"##;

/// A pane whose program ends stays, to be used again (`on`), or closes with it as before (`off`).
const HOLD: &str = r##"
    if [ @HOLD@ = on ];
    then "@TMUX@" -S "@SOCKET@" set-option -p -t "@PANE@" remain-on-exit on;
    else "@TMUX@" -S "@SOCKET@" set-option -pu -t "@PANE@" remain-on-exit;
    fi 2>/dev/null && echo held;
    exit 0
"##;

/// Waits for the old process to end, and has the session started again. Run a second time because
/// its answer was lost, it finds the session back and leaves it alone.
const AGAIN: &str = r##"
    p=@PID@; id=@ID@; c="${VARP_CLAUDE_DIR:-$HOME/.claude}"; i=0;
    while kill -0 $p 2>/dev/null; do
        i=$((i+1)); [ $i -gt 40 ] && { echo runs; exit 0; }; sleep 0.2;
    done;
    back() {
        for f in "$c"/sessions/*.json; do
            grep -qs "\"sessionId\":\"$id\"" "$f" || continue;
            n=${f##*/}; n=${n%.json};
            [ "$n" != $p ] && kill -0 "$n" 2>/dev/null || continue;
            echo "back=$n"; grep -o "\"version\":\"[^\"]*\"" "$f" | head -n 1; return 0;
        done;
        return 1;
    };
    calm() { ps -axo ppid= | tr -d " " | grep -qx "$1" && return 1; return 0; };
    @THEN@
"##;

/// [`AGAIN`] in tmux. What the pane's own command still does after the program has ended (it may
/// save something) is let finish first. A pane with another process than `@ROOT@` was used again
/// already. (tmux does not say which process it was once that has ended.) The search path is the
/// one the session had: tmux gives the pane that of the program that asks, and an app or a call
/// over ssh has next to none.
const IN_TMUX: &str = r##"
    t="@PANE@"; root=@ROOT@; w="@PATH@";
    mux() { PATH="${w:-$PATH}" "@TMUX@" -S "@SOCKET@" "$@" 2>/dev/null; };
    ask() { mux display-message -p -t "$t" "$1"; };
    dead() { [ "$(ask "#{pane_dead}")" = 1 ]; };
    finish() { mux set-option -pu -t "$t" remain-on-exit; exit 0; };
    back && finish;
    if dead || [ "$(ask "#{pane_pid}")" = "$root" ]; then
        i=0; k=0;
        while [ $k -lt 3 ] && [ $i -lt 75 ]; do
            dead && break;
            if calm $root; then k=$((k+1)); else k=0; fi;
            i=$((i+1)); sleep 0.2;
        done;
        { @RESPAWN@; } || { echo failed; exit 0; };
    fi;
    i=0;
    while [ $i -lt 300 ]; do
        back && finish;
        dead && { echo ended; exit 0; };
        i=$((i+1)); sleep 0.3;
    done;
    echo silent; finish
"##;

/// A window of screen whose program ends stays (`on`), or closes with it as before (`off`). The two
/// keys are Control-A and Control-R: with `zombie`, screen takes them for closing such a window and
/// for running its command again. It is one setting for the whole session.
const HOLD_WINDOW: &str = r##"
    if [ @HOLD@ = on ]; then set -- "$(printf "\001\022")"; else set -- @ZOMBIE@; fi;
    SCREENDIR="@SDIR@" "@SCREEN@" -S "@SNAME@" -X zombie "$@" > /dev/null 2>&1 && echo held;
    exit 0
"##;

/// [`AGAIN`] in a window of screen. It is not told another command, so it is closed, and one with
/// the same number takes its place. Meanwhile a third one keeps the session. That goes in one
/// message, which screen does in one go. The third one is closed by its name, on its own: a `kill`
/// for whatever is in front would hit the new program when it is not there. The dead window of a
/// program that does not start stays, and the session with it, until it is given up. (Apple's screen
/// passes over that setting in the first half second after a window was replaced.)
const IN_SCREEN: &str = r##"
        say() { SCREENDIR="@SDIR@" "@SCREEN@" -S "@SNAME@" "$@" > /dev/null 2>&1; };
    as_before() { sleep 2; say -X zombie @ZOMBIE@; };
    i=0; while kill -0 @ROOT@ 2>/dev/null && [ $i -lt 75 ]; do i=$((i+1)); sleep 0.2; done;
    back && { as_before; exit 0; };
    say -p @N@ -X eval
        "screen -t varp-hold /bin/sleep 20" "select @N@" "kill" "chdir \"@CWD@\""
        "screen -t claude @N@ @COMMAND@" "chdir \"@STARTS@\"";
    say -p varp-hold -X kill;
    i=0;
    while [ $i -lt 300 ]; do back && { as_before; exit 0; }; i=$((i+1)); sleep 0.3; done;
    echo silent
"##;
/// What Apple's screen takes in one message is cut off beyond this.
const LONGEST_MESSAGE: usize = 900;

/// [`AGAIN`] at a shell, up to its prompt.
const TO_PROMPT: &str = r##"
    u=@PARENT@; back && exit 0; i=0; k=0;
    while [ $i -lt 75 ]; do
        kill -0 $u 2>/dev/null || { echo ended; exit 0; };
        case "$(ps -o stat= -p $u)" in
            *+*) if calm $u; then k=$((k+1)); else k=0; fi;;
            *) k=0;;
        esac;
        [ $k -ge 3 ] && { echo prompt; exit 0; };
        i=$((i+1)); sleep 0.2;
    done;
    echo silent
"##;

/// And from there on, once the command was typed.
const FROM_PROMPT: &str = r##"
    i=0;
    while [ $i -lt 300 ]; do back && exit 0; i=$((i+1)); sleep 0.3; done;
    echo silent
"##;

/// The question about background work comes up this soon after "/exit".
const ASKED_WITHIN: Duration = Duration::from_millis(2500);
/// How often [`AGAIN`] is asked again while the program takes its time to end (8 s each).
const ENDS_WITHIN: usize = 5;
/// The longest [`AGAIN`] takes: the end, the calm, the start.
const AGAIN_TIMEOUT: Duration = Duration::from_secs(130);
const LOOK_TIMEOUT: Duration = Duration::from_secs(12);
/// From the start of the process until its prompt is on screen: a long conversation is read first.
const READY_WITHIN: Duration = Duration::from_secs(60);
/// Until its status line has told which model it is on.
const TOLD_WITHIN: Duration = Duration::from_secs(8);

/// What a client asked for along with it.
#[derive(Debug, Default, Clone)]
pub(in super::super) struct Wish {
    /// What runs in the background is stopped. Otherwise a session with such work is left alone.
    pub stop_tasks: bool,
    /// One of all sessions there are, not picked by hand: one on a model of its own is left alone.
    /// It would read its whole conversation anew on this computer, which can take very long.
    pub one_of_all: bool,
    /// What was typed in the pane to start what runs there, and whether a secret in it is hidden.
    pub typed: Option<(String, bool)>,
}

/// The computer the session runs on.
#[derive(Clone)]
enum Machine {
    Here(Option<PathBuf>),
    Far(far::Route),
}

impl Machine {
    fn sh(&self, script: &str, timeout: Duration) -> Option<String> {
        match self {
            Self::Here(config) => {
                let mut command = Command::new("/bin/sh");
                command
                    .args(["-c", script])
                    .stdin(Stdio::null())
                    .stderr(Stdio::null());
                if let Some(config) = config {
                    command.env("VARP_CLAUDE_DIR", config);
                }
                far::printed(command, timeout)
            }
            Self::Far(route) => far::script(route, script, timeout),
        }
    }

    async fn run(&self, script: String, timeout: Duration) -> Option<String> {
        let machine = self.clone();
        tokio::task::spawn_blocking(move || machine.sh(&script, timeout))
            .await
            .ok()
            .flatten()
    }
}

/// What [`LOOK`] found.
#[derive(Debug, Default, Clone, PartialEq)]
struct Stands {
    /// The program's command line.
    args: String,
    /// The process above it, and its command line.
    parent: u32,
    above: String,
    /// The same conversation is open in this process, too.
    other: Option<u32>,
    /// tmux and its socket, when the program runs in the pane that its record names.
    tmux: Option<(String, String)>,
    /// The first process of that pane, and the command the pane was started with.
    root: u32,
    start: String,
    /// The program's search path. Empty when it is not known, or would not go into a script.
    path: String,
    /// The window of screen that the program was started in.
    window: Option<Window>,
    /// It runs in a screen with more windows than its own, or one that is shown in two places.
    crowded: bool,
    /// What was typed at the pane's own prompt, and whether a secret in it is hidden.
    typed: Option<(String, bool)>,
}

impl Stands {
    /// `None` when the session has ended.
    fn read(printed: &str) -> Option<Self> {
        let mut found = Self::default();
        let mut whole = false;
        let (mut binary, mut socket) = (String::new(), String::new());
        for line in printed.lines() {
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            match key {
                "args" => found.args = value.to_owned(),
                "parent" => found.parent = value.parse().ok()?,
                "above" => found.above = value.to_owned(),
                "other" => found.other = value.parse().ok(),
                "tmux" => binary = value.to_owned(),
                "socket" => socket = value.to_owned(),
                "root" => found.root = value.parse().ok()?,
                "start" => found.start = value.to_owned(),
                "path" if is_plain_search_path(value) => found.path = value.to_owned(),
                "state" => whole = value == "runs",
                _ => {}
            }
        }
        // Both go into the next script.
        if is_plain_path(&binary) && is_plain_path(&socket) {
            found.tmux = Some((binary, socket));
        }
        whole.then_some(found)
    }
}

fn is_plain_path(path: &str) -> bool {
    path.starts_with('/')
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
}

fn is_plain_search_path(path: &str) -> bool {
    path.chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+@:~, =()".contains(c))
}

/// How the session comes back.
#[derive(Debug, Clone, PartialEq)]
enum Way {
    /// tmux runs the pane's own command again.
    Own,
    /// tmux runs this in the pane.
    Command(String),
    /// screen runs this in the window.
    InWindow(String, Window),
    /// This is typed at the shell above it.
    Typed(String),
}

/// The model and effort a session is on.
#[derive(Debug, Default, Clone, PartialEq)]
struct Settings {
    model: Option<String>,
    effort: Option<String>,
}

impl Settings {
    /// As options for Claude Code. Without them a resumed session is on the model of its last
    /// answer, and on the default effort.
    fn options(&self) -> Vec<String> {
        let plain = |value: &&String| {
            value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-[]".contains(c))
        };
        let option = |name: &str, value: &Option<String>| {
            value
                .as_ref()
                .filter(plain)
                .map(|value| format!("--{name}={value}"))
        };
        [option("model", &self.model), option("effort", &self.effort)]
            .into_iter()
            .flatten()
            .collect()
    }

    fn told(&self) -> Value {
        json!({
            "model": self.model.as_deref().map(|id| model_name(id).unwrap_or_else(|| id.to_owned())),
            "effort": self.effort,
        })
    }
}

fn way(stands: &Stands, id: &str, name: &str, now: &Settings) -> Result<Way, String> {
    // First what is certain: a pane that was started with a command of its own may have come to
    // a prompt since (`exec zsh`, or a shell that tmux is told to start), and that command would
    // bring back the shell alone.
    if is_shell_at_prompt(&stands.above) {
        // The person's own words count only for a pane whose program is this one.
        let typed = stands
            .typed
            .as_ref()
            .filter(|(typed, _)| is_claude_itself(typed));
        let front = match typed {
            Some((typed, hidden)) => values_in_front(typed, *hidden)?,
            None => String::new(),
        };
        let command = resume_command(&stands.args, id, now)?;
        return Ok(Way::Typed(front + &command));
    }
    // As tmux prints it: in double quotes when it has blanks.
    let start = stands.start.trim().trim_matches('"');
    if stands.tmux.is_some() && !start.is_empty() {
        if is_claude_itself(start) {
            let front = values_in_front(start, false)?;
            let command = resume_command(&stands.args, id, now)?;
            return Ok(Way::Command(front + &command));
        }
        return match conversation_of(&stands.args) {
            // It has resumed this conversation before.
            Some(("resume", known)) if known == id => Ok(Way::Own),
            // It began it, under a name of its own.
            Some(("began", known)) if known == id && names(start, name) => Ok(Way::Own),
            _ => Err(
                "the command its tmux pane was started with is not known to bring back this \
                      conversation"
                    .to_owned(),
            ),
        };
    }
    if stands.crowded {
        return Err("its screen has other windows, or is shown in two places".to_owned());
    }
    if stands.window.as_ref().is_some_and(|window| window.given) {
        return Err("it was started with a variable in front, which Varp cannot repeat".to_owned());
    }
    if let Some(window) = &stands.window {
        // No shell reads it there.
        let command = resume_command(&stands.args, id, now)?.replace('\\', "");
        return Ok(Way::InWindow(command, window.clone()));
    }
    Err("it was started by a program or a script".to_owned())
}

/// What [`IN_SCREEN`] and [`HOLD_WINDOW`] need filled in. An error when it does not fit into what
/// screen reads: then nothing is touched.
fn message_for(
    command: &str,
    window: &Window,
    cwd: &str,
) -> Result<Vec<(&'static str, String)>, OpError> {
    let values = vec![
        ("@SCREEN@", window.program.clone()),
        ("@SDIR@", window.folder.clone()),
        ("@SNAME@", window.session.clone()),
        ("@N@", window.number.clone()),
        ("@ROOT@", window.root.to_string()),
        ("@CWD@", cwd.to_owned()),
        ("@STARTS@", window.starts_in.clone()),
        ("@COMMAND@", command.to_owned()),
        ("@ZOMBIE@", window.zombie.clone()),
    ];
    // Blanks may stand in a folder, and nothing that a shell or screen would read as more.
    let plain = |c: char| c.is_alphanumeric() || "/._-+@,:=~[] ".contains(c);
    let fits = values.iter().all(|(_, value)| value.chars().all(plain));
    let length: usize = values.iter().map(|(_, value)| value.len()).sum();
    if !fits || length > LONGEST_MESSAGE - 250 || cwd.is_empty() {
        let why = "it runs in screen, which cannot be told to start it again here";
        return Err(OpError::new("unsupported", why));
    }
    Ok(values)
}

/// `claude`, with options or without, and nothing after it but another try of the same:
/// `claude --continue || claude`.
fn is_claude_itself(command: &str) -> bool {
    command.split("||").all(|command| {
        !command.contains([';', '&', '|', '(', '`', '$', '<', '>'])
            && command
                .split_whitespace()
                .find(|word| !word.contains('=') && *word != "exec" && *word != "env")
                .is_some_and(is_claude)
    })
}

/// `CLAUDE_CONFIG_DIR=... ` in front of `claude`: without it, it would look for the conversation
/// somewhere else. An error when that cannot be typed again as it was.
fn values_in_front(command: &str, hidden: bool) -> Result<String, String> {
    let words = command.split_whitespace();
    let words = words.filter(|word| !matches!(*word, "exec" | "env"));
    let values: Vec<&str> = words.take_while(|word| !is_claude(word)).collect();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@:,=~".contains(c);
    let fits = !hidden && values.iter().all(|value| value.chars().all(plain));
    match (values.is_empty(), fits) {
        (true, _) => Ok(String::new()),
        (false, true) => Ok(values.join(" ") + " "),
        (false, false) => {
            Err("it was started with a variable in front, which Varp cannot repeat".to_owned())
        }
    }
}

fn is_claude(word: &str) -> bool {
    word.rsplit('/').next() == Some("claude")
}

/// Whether `word` stands in a command as a word of its own.
fn names(command: &str, word: &str) -> bool {
    !word.is_empty()
        && command
            .split(|c: char| c.is_whitespace() || "'\";&|()=\\".contains(c))
            .any(|part| part == word)
}

/// The conversation a command line of Claude Code names, and whether it resumed or began it.
fn conversation_of(args: &str) -> Option<(&'static str, &str)> {
    let words: Vec<&str> = args.split_whitespace().collect();
    let mut found = None;
    for (at, word) in words.iter().enumerate() {
        for (option, how) in [
            ("--resume", "resume"),
            ("-r", "resume"),
            ("--session-id", "began"),
        ] {
            if *word == option {
                found = words.get(at + 1).map(|id| (how, *id)).or(found);
            } else if let Some(id) = word
                .strip_prefix(option)
                .and_then(|rest| rest.strip_prefix('='))
            {
                found = Some((how, id));
            }
        }
    }
    found
}

/// A shell that a person types into: started without anything to run. (Varp starts fish as `fish -f
/// no-mark-prompt --login --init-command ...`, which only prepares it.)
fn is_shell_at_prompt(command: &str) -> bool {
    let mut words = command.split_whitespace();
    let shell = words
        .next()
        .and_then(|word| word.trim_start_matches('-').rsplit('/').next());
    if !matches!(
        shell,
        Some("zsh" | "bash" | "fish" | "sh" | "dash" | "ksh" | "nu")
    ) {
        return false;
    }
    let is_fish = shell == Some("fish");
    while let Some(word) = words.next() {
        match word.strip_prefix("--") {
            Some(option) if option.starts_with("command") => return false,
            // What it runs first may have any words: nothing after them can be told.
            Some(option) if is_fish && option.starts_with("init-command") => return true,
            // `--norc`, `--login`
            Some(option) => {
                if matches!(option, "rcfile" | "init-file") {
                    words.next();
                }
            }
            None if is_fish && matches!(word, "-f" | "-C") => {
                if word == "-C" {
                    return true;
                }
                words.next();
            }
            // `-c`, also among others: `-ic`
            None if word.starts_with('-') && !word.contains('c') => {}
            None => return false,
        }
    }
    true
}

/// What resumes the conversation `id` with the options its program was started with. An option
/// that is not known here may take words of its own, which cannot be told from a message: then the
/// session is left alone rather than started without it.
fn resume_command(args: &str, id: &str, now: &Settings) -> Result<String, String> {
    const ALONE: &[&str] = &[
        "--dangerously-skip-permissions",
        "--allow-dangerously-skip-permissions",
        "--chrome",
        "--no-chrome",
        "--ide",
        "--verbose",
        "--strict-mcp-config",
    ];
    const WITH_VALUE: &[&str] = &[
        "--permission-mode",
        "--remote-control",
        "--settings",
        "--mcp-config",
        "--agent",
    ];
    // Said anew, or part of the conversation.
    const DROPPED: &[&str] = &["--continue", "-c", "--fork-session"];
    const DROPPED_WITH_VALUE: &[&str] = &[
        "--resume",
        "-r",
        "--session-id",
        "--model",
        "--effort",
        "--name",
        "-n",
    ];
    let mut words = args
        .split_whitespace()
        .skip_while(|word| !is_claude(word))
        .skip(1)
        .peekable();
    let mut command = vec!["claude".to_owned(), "--resume".to_owned(), id.to_owned()];
    while let Some(word) = words.next() {
        if !word.starts_with('-') {
            // The message it was started with, said long ago. Where its words end is not
            // known here: a word in it that reads like an option may be one, written after
            // the message, or part of what was said. It is not repeated on a guess, which
            // could start the session with permissions it never had.
            let named = words.find(|word| {
                let name = word.split('=').next().unwrap_or(word);
                ALONE.contains(word) || WITH_VALUE.contains(&name)
            });
            if let Some(word) = named {
                let name = word.split('=').next().unwrap_or(word);
                return Err(format!(
                    "it was started with a message, and Varp cannot tell whether {name} after it is an option"
                ));
            }
            break;
        }
        let name = word.split('=').next().unwrap_or(word);
        if DROPPED.contains(&word) {
        } else if DROPPED_WITH_VALUE.contains(&name) {
            if name == word {
                words.next_if(|next| !next.starts_with('-'));
            }
        } else if ALONE.contains(&word) {
            command.push(word.to_owned());
        } else if WITH_VALUE.contains(&name) {
            command.push(word.to_owned());
            if name == word {
                command.extend(
                    words
                        .next_if(|next| !next.starts_with('-'))
                        .map(str::to_owned),
                );
            }
        } else {
            return Err(format!(
                "it was started with {name}, which Varp cannot repeat"
            ));
        }
    }
    command.extend(now.options());
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_=./:@,+~[]".contains(c);
    if !command.iter().all(|word| word.chars().all(plain)) {
        return Err("it was started with options that Varp cannot repeat".to_owned());
    }
    // A shell reads it: "[1m]" is part of a name and no pattern.
    Ok(command.join(" ").replace('[', "\\[").replace(']', "\\]"))
}

/// What [`AGAIN`] printed.
#[derive(Debug, PartialEq)]
enum Went {
    /// The old process has not ended.
    Runs,
    /// The session runs again, in this version.
    Back(String),
    Prompt,
    /// Nothing came back, and why.
    Lost(&'static str),
}

fn went(printed: &str) -> Went {
    if let Some((_, rest)) = printed.split_once("back=") {
        let version = rest
            .split("\"version\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next());
        return Went::Back(version.unwrap_or_default().to_owned());
    }
    match printed.trim() {
        "runs" => Went::Runs,
        "prompt" => Went::Prompt,
        "failed" => Went::Lost("tmux did not start it again"),
        "ended" => Went::Lost("the command that starts it ended at once"),
        "silent" => Went::Lost("it did not come up"),
        _ => Went::Lost("its computer did not answer"),
    }
}

/// A script on one line, with what it needs filled in.
fn script(template: &str, values: &[(&str, &str)]) -> String {
    let line = template
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    // The script goes to a shell inside single quotes. Every value is checked where it
    // comes from; should one with a quote get here all the same, nothing is run.
    if values.iter().any(|(_, value)| value.contains('\'')) {
        log::warn!("a script was not run: one of its values holds a quote");
        return "exit 64".to_owned();
    }
    values
        .iter()
        .fold(line, |script, (key, value)| script.replace(key, value))
}

/// The pane a record names: `session:@window.%pane`.
fn pane_of(record: &Record) -> &str {
    record
        .tmux
        .rsplit('.')
        .next()
        .filter(|pane| {
            pane.strip_prefix('%').is_some_and(|number| {
                !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
            })
        })
        .unwrap_or_default()
}

fn is_about_background_work(question: &Question) -> bool {
    question.title == "Background work is running"
        || question
            .choices
            .iter()
            .any(|choice| choice.text == "Exit and stop tasks")
}

/// Answers "Background work is running", when it is up. `Some` when the session stays, with what
/// runs there.
async fn background_work(
    pane: &impl Pane,
    screen: &Screen,
    stop: bool,
) -> Result<Option<OpError>, OpError> {
    let Some(question) = &screen.question else {
        return Ok(None);
    };
    if !is_about_background_work(question) {
        return Ok(None);
    }
    let wanted = if stop { "Exit and stop tasks" } else { "Stay" };
    let choice = question.choices.iter().find(|choice| choice.text == wanted);
    match choice {
        Some(choice) => act::answer(pane, &question.id, choice.id).await?,
        None => act::leave(pane).await?,
    }
    if stop && choice.is_some() {
        return Ok(None);
    }
    let what: Vec<&str> = question
        .details
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty() && !line.starts_with("The following will stop"))
        .collect();
    Ok(Some(OpError::new("background", what.join("\n"))))
}

/// Ends the program and brings the same conversation back. The answer says the version it runs
/// now, and the model and effort when they are not the ones it had.
pub(in super::super) async fn restart(
    found: Box<Found>,
    pane: &impl Pane,
    wish: Wish,
) -> Result<Value, OpError> {
    let gone = || OpError::not_found("the session has ended");
    let machine = match &found.place {
        Place::Here { .. } => Machine::Here(found.record.config.clone()),
        Place::Far { route, .. } => Machine::Far(route.clone()),
    };
    let record = found.record.clone();
    // One of all that had an update: it got it meanwhile, from its own row or another computer
    // that shows the same session.
    if wish.one_of_all && record.update.is_none() {
        return Ok(json!({ "version": record.version }));
    }
    if record.job.is_some() {
        let why = "Claude Code runs it in the background, and takes it to a new version by itself";
        return Err(OpError::new("unsupported", why));
    }
    if matches!(machine, Machine::Here(_))
        && !record.cwd.is_empty()
        && !Path::new(&record.cwd).is_dir()
    {
        return Err(OpError::new(
            "unsupported",
            "its folder is not there any more",
        ));
    }
    let before = settings(found).await;
    if wish.one_of_all
        && before
            .model
            .as_deref()
            .is_some_and(|model| model_name(model).is_none())
    {
        return Err(OpError::new("own_model", "it runs on a model of its own"));
    }
    if !transcript::valid_id(&record.session) {
        return Err(gone());
    }
    act::at_rest(pane).await?;

    // How it comes back, before anything is touched.
    let pid = record.pid.to_string();
    let tmux_pane = pane_of(&record);
    let known = [
        ("@PID@", pid.as_str()),
        ("@PANE@", tmux_pane),
        ("@ID@", record.session.as_str()),
    ];
    let printed = machine
        .run(script(LOOK, &known), LOOK_TIMEOUT)
        .await
        .ok_or_else(|| OpError::new("unavailable", "the session's computer did not answer"))?;
    let mut stands = Stands::read(&printed).ok_or_else(gone)?;
    if matches!(machine, Machine::Here(_)) {
        let pid = record.pid;
        let window = tokio::task::spawn_blocking(move || {
            let look = Look::here()?;
            Some((window_of(pid, &look), is_crowded(pid, &look)))
        });
        (stands.window, stands.crowded) = window.await.ok().flatten().unwrap_or_default();
    }
    stands.typed = wish.typed.clone();
    if stands.other.is_some() {
        return Err(OpError::new(
            "unsupported",
            "its conversation is open a second time",
        ));
    }
    let way = way(&stands, &record.session, &record.name, &before)
        .map_err(|why| OpError::new("unsupported", why))?;
    let (root, parent) = (stands.root.to_string(), stands.parent.to_string());
    let (binary, socket) = stands.tmux.clone().unwrap_or_default();
    let window = match &way {
        Way::InWindow(command, window) => Some(message_for(command, window, &record.cwd)?),
        _ => None,
    };
    let mut values = known.to_vec();
    if let Some(window) = &window {
        values.extend(window.iter().map(|(key, value)| (*key, value.as_str())));
    }
    values.extend([
        ("@TMUX@", binary.as_str()),
        ("@SOCKET@", socket.as_str()),
        ("@ROOT@", root.as_str()),
        ("@PARENT@", parent.as_str()),
        ("@PATH@", stands.path.as_str()),
    ]);

    // A pane that closes with its program would take the session's place along.
    let in_screen = window.is_some();
    let template = if in_screen { HOLD_WINDOW } else { HOLD };
    let hold = |on: &str| script(&template.replace("@HOLD@", on), &values);
    let in_tmux = matches!(way, Way::Own | Way::Command(_));
    let is_held = in_tmux || in_screen;
    if is_held {
        let held = machine.run(hold("on"), LOOK_TIMEOUT).await;
        if held.is_none_or(|held| held.trim() != "held") {
            let why = match in_screen {
                true => "its screen does not answer",
                false => "its tmux does not keep a pane whose program ends (3.0 or newer does)",
            };
            return Err(OpError::new("unsupported", why));
        }
    }
    let left_alone = async |err: OpError| {
        if is_held {
            let _ = machine.run(hold("off"), LOOK_TIMEOUT).await;
        }
        err
    };
    let respawn = match &way {
        Way::Own => {
            let options = before.options().join(" ");
            let plain = r#"mux respawn-pane -k -t "$t""#;
            if options.is_empty() {
                plain.to_owned()
            } else {
                // For a command that wants to pass them on. An older tmux has no "-e".
                format!(
                    r#"mux respawn-pane -k -e "VARP_RESUME_FLAGS={options}" -t "$t" || {plain}"#
                )
            }
        }
        Way::Command(command) => {
            // In double quotes for the script's shell: the one tmux starts takes the "\[" away.
            let command = command.replace('\\', "\\\\");
            format!(r#"mux respawn-pane -k -t "$t" "{command}""#)
        }
        Way::InWindow(..) | Way::Typed(_) => String::new(),
    };
    let first = if in_tmux {
        IN_TMUX.replace("@RESPAWN@", &respawn)
    } else if in_screen {
        IN_SCREEN.to_owned()
    } else {
        TO_PROMPT.to_owned()
    };
    let first = script(&AGAIN.replace("@THEN@", &first), &values);
    if let Err(err) = act::enter(pane, "/exit").await {
        return Err(left_alone(err).await);
    }

    // From here on it is brought back whatever the pane shows, or whether it is still there: by a
    // process of its own that is begun at once, and goes on when this app is quit just now.
    let mut begun = Some(tokio::spawn({
        let (machine, first) = (machine.clone(), first.clone());
        async move { machine.run(first, AGAIN_TIMEOUT).await }
    }));
    let asked = Instant::now();
    let mut result = Went::Runs;
    for _ in 0..ENDS_WITHIN {
        // The program may ask about what runs in the background.
        while let Ok(screen) = act::screen(pane).await {
            match background_work(pane, &screen, wish.stop_tasks).await {
                Ok(Some(stays)) => return Err(left_alone(stays).await),
                Ok(None) if screen.ready && asked.elapsed() < ASKED_WITHIN => {}
                _ => break,
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let printed = match begun.take() {
            Some(begun) => begun.await.ok().flatten(),
            None => machine.run(first.clone(), AGAIN_TIMEOUT).await,
        };
        result = printed.map_or(Went::Lost("its computer did not answer"), |printed| {
            went(&printed)
        });
        if result != Went::Runs {
            break;
        }
    }
    if let (Went::Prompt, Way::Typed(command)) = (&result, &way) {
        // The program has ended by now: whoever reads this needs to know how to bring it back.
        pane.run(command).await.map_err(|err| {
            OpError::new(
                "lost",
                format!(
                    "{}. To resume it: claude --resume {}",
                    err.message, record.session
                ),
            )
        })?;
        let then = script(&AGAIN.replace("@THEN@", FROM_PROMPT), &values);
        result = machine
            .run(then, AGAIN_TIMEOUT)
            .await
            .map_or(Went::Lost("its computer did not answer"), |printed| {
                went(&printed)
            });
    }
    let version = match result {
        Went::Back(version) => version,
        Went::Runs => {
            // Something else is asked, perhaps: that is for the person.
            return Err(left_alone(OpError::new("asks", "it did not end")).await);
        }
        Went::Lost(why) => {
            return Err(OpError::new(
                "lost",
                format!("{why}. To resume it: claude --resume {}", record.session),
            ));
        }
        Went::Prompt => return Err(OpError::new("lost", "it did not come up")),
    };

    let mut answer = json!({ "version": version });
    let started = Instant::now();
    while started.elapsed() < READY_WITHIN {
        match act::screen(pane).await {
            Ok(screen) if screen.question.is_some() || screen.menu.is_some() => {
                answer["asks"] = json!(true);
                break;
            }
            Ok(screen) if !screen.ready => {}
            _ => break,
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if let Some(now) = told(&machine, &record, &version).await {
        let changed = |was: &Option<String>, is: &Option<String>| matches!((was, is), (Some(was), Some(is)) if was != is);
        if changed(&before.model, &now.model) || changed(&before.effort, &now.effort) {
            answer["was"] = before.told();
            answer["now"] = now.told();
        }
    }
    Ok(answer)
}

/// What the session is on, as it last said.
async fn settings(mut found: Box<Found>) -> Settings {
    tokio::task::spawn_blocking(move || {
        let mut now = found.snapshot();
        if found.is_far() {
            // The first look does not ask the other computer.
            now = found.snapshot();
        }
        now.map(|now| Settings {
            model: now.model.map(|model| model.id),
            effort: now.effort,
        })
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// What the new process says it is on, from the add-on's report. `None` when there is none.
async fn told(machine: &Machine, record: &Record, version: &str) -> Option<Settings> {
    let started = Instant::now();
    loop {
        let (machine, id) = (machine.clone(), record.session.clone());
        let report = tokio::task::spawn_blocking(move || match machine {
            Machine::Here(_) => {
                let reports = super::super::addon::reports(&dirs::home_dir()?);
                std::fs::read_to_string(reports.join(format!("{id}.json"))).ok()
            }
            Machine::Far(route) => far::numbers(&route, &id)?.0,
        })
        .await
        .ok()
        .flatten()?;
        let status = serde_json::from_str::<Value>(&report).ok()?["status"].take();
        // Of the version that was there before: the old process wrote it.
        if version != record.version && status["version"] == version {
            let text = |value: &Value| value.as_str().map(str::to_owned);
            return Some(Settings {
                model: text(&status["model"]["id"]),
                effort: text(&status["effort"]["level"]),
            });
        }
        if version == record.version || started.elapsed() > TOLD_WITHIN {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[cfg(test)]
#[path = "restart_tests.rs"]
mod tests;
