//! GNU screen, Apple's 4.00.03 as well as 4.2 to 5: one server for each session, with several
//! numbered windows. The server reads and writes the client's terminal itself: that is what ties
//! the two together.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::super::sessions::folder_and_start;
use super::system::{Ask, Open, script};
use super::{Client, Keeper, Kept, Look, Shows, View, called, quoted, typed};

pub(super) struct Screen;

/// Where the session of a server is: its folder, and `<server's process>.<name>`.
struct Session {
    folder: PathBuf,
    whole: String,
}

impl Session {
    fn of(server: u32, look: &Look) -> Option<Self> {
        let address = look.address_of(server)?;
        let folder = address.parent()?.to_owned();
        let own = format!("{server}.");
        // It is renamed by renaming its file, of which a socket does not know.
        let mut names = look.system.names(&folder).into_iter();
        let whole = names
            .find(|name| name.starts_with(&own))
            .or_else(|| Some(address.file_name()?.to_str()?.to_owned()))?;
        whole.contains('.').then_some(Self { folder, whole })
    }

    fn kept(&self, program: &str, server: u32) -> Kept {
        let name = self.whole.split_once('.').map_or("", |(_, name)| name);
        Kept {
            by: "screen",
            name: name.to_owned(),
            // Taken along from another terminal that still shows it ("-d"), as with tmux.
            back: format!("{}{program} -d -r {}", self.in_front(), quoted(&self.whole)),
            server: Some(server),
        }
    }

    /// `SCREENDIR=... ` where the session is not in a folder that screen looks in by itself.
    fn in_front(&self) -> String {
        const USUAL: [&str; 3] = ["/screen/S-", "/screens/S-", "/uscreens/S-"];
        let folder = self.folder.to_string_lossy();
        let usual =
            folder.ends_with("/.screen") || USUAL.iter().any(|usual| folder.contains(usual));
        match usual {
            true => String::new(),
            false => format!("SCREENDIR={} ", quoted(&folder)),
        }
    }
}

impl Keeper for Screen {
    fn name(&self) -> &'static str {
        "screen"
    }

    fn programs(&self) -> &[&'static str] {
        // The server writes its own name in capitals (a Linux kernel goes on calling it "screen").
        &["screen", "SCREEN"]
    }

    fn view(&self, client: &Client, look: &Look) -> Option<View> {
        let server = look.server_of(self, client)?;
        let session = Session::of(server, look)?;
        let in_window = |pid: &u32| look.terminal(*pid).is_some();
        let windows = look.children(server).iter().copied().filter(in_window);
        let windows: Vec<u32> = windows.collect();
        Some(View {
            kept: session.kept(&typed(client), server),
            shows: match windows.as_slice() {
                [] => Shows::Nothing,
                [only] => Shows::Window(*only),
                _ => Shows::OneOf(windows),
            },
            title: None,
        })
    }

    /// By the numbers of the windows: that of the one in view, asked from the client's terminal,
    /// and those of `windows`, each asked from its own. (What a window's programs were told when
    /// they started is not so any more once two windows have changed places.)
    fn which(&self, client: &Client, view: &View, windows: &[u32], look: &Look) -> Option<u32> {
        let terminal = |window: &u32| look.terminal(*window).map(str::to_owned);
        let own: Vec<String> = windows.iter().filter_map(terminal).collect();
        let shown = self.shown(client, view.kept.server?, &own, look)?;
        let on_it = |window: &&u32| look.terminal(**window) == Some(&shown);
        one(windows.iter().filter(on_it)).copied()
    }

    fn sessions(&self, server: u32, look: &Look) -> Vec<Kept> {
        let program = called(server, "screen", look);
        let session = Session::of(server, look);
        let kept = session.map(|session| session.kept(&program, server));
        kept.into_iter().collect()
    }

    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String> {
        const TAKE_A_WORD: &str = "cehpsStT";
        const ATTACH: &str = "rRxdD";
        const ASK: &str = "lwXQvi";
        let (mut at, mut attaches, mut takes_away, mut named) = (0, false, false, false);
        while let Some(flags) = words.get(at).and_then(|word| word.strip_prefix('-')) {
            at += 1;
            for (place, flag) in flags.char_indices() {
                if ASK.contains(flag) {
                    return None;
                }
                attaches |= ATTACH.contains(flag);
                takes_away |= matches!(flag, 'd' | 'D');
                if TAKE_A_WORD.contains(flag) {
                    named |= flag == 'S';
                    // It is the rest of this word, or the next one.
                    at += usize::from(place + flag.len_utf8() == flags.len());
                    break;
                }
            }
        }
        if attaches && (named || at < words.len()) {
            return None;
        }
        // One that attaches takes the session that is free, and by now that may be another one. How
        // it attaches is up to the person who typed it: a second one beside another terminal stays
        // that.
        Some(match (attaches, takes_away) {
            (true, true) => {
                let how = format!(" {} ", words.join(" "));
                kept.back.replacen(" -d -r ", &how, 1)
            }
            (true, false) => kept.beside(),
            (false, _) => kept.back.clone(),
        })
    }

    fn can_be_left(&self) -> bool {
        true
    }

    fn leave(&self, client: &Client, view: &View, look: &Look) -> Option<Ask> {
        self.question(view.kept.server?, &["-X", "detach"], &client.terminal, look)
    }
}

/// The only one there is.
fn one<T>(mut all: impl Iterator<Item = T>) -> Option<T> {
    let first = all.next();
    first.filter(|_| all.next().is_none())
}

/// Which window a client showed when it was asked last, and how things stood then.
struct Stood {
    /// When something was typed on the client's terminal.
    typed: u128,
    /// The terminals of the windows it was about, and that of the one in view.
    about: Vec<String>,
    shown: String,
    asked: u128,
}
static KNOWN: Mutex<BTreeMap<u32, Stood>> = Mutex::new(BTreeMap::new());

/// Windows are changed with two keys, or from elsewhere. An answer counts further on only when
/// nothing had been typed for a while (Linux notes it every 8 s), and not for long.
const CALM: Duration = Duration::from_secs(9);
const COUNTS_FOR: Duration = Duration::from_secs(45);

impl Screen {
    /// Asked with the server's own program (another version prints "Invalid message" on
    /// everybody's screen), and from a terminal, by which the server picks the client or window.
    fn question(&self, server: u32, what: &[&str], from: &str, look: &Look) -> Option<Ask> {
        let session = Session::of(server, look)?;
        let words = what.iter().map(|word| (*word).to_owned());
        Some(Ask {
            whom: whom(server),
            program: look.system.program(server)?,
            args: ["-S".to_owned(), session.whole]
                .into_iter()
                .chain(words)
                .collect(),
            env: vec![("SCREENDIR", session.folder.to_str()?.to_owned())],
            from: Some(from.to_owned()),
        })
    }

    /// The terminal, one of `windows`, of the window that the client shows.
    fn shown(
        &self,
        client: &Client,
        server: u32,
        windows: &[String],
        look: &Look,
    ) -> Option<String> {
        let typed = look.system.typed_at(&client.terminal)?;
        let now = look.system.now();
        let since = |then: u128| {
            let ago = u64::try_from(now.saturating_sub(then)).unwrap_or(u64::MAX);
            Duration::from_nanos(ago)
        };
        let known = || KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(stood) = known().get(&client.pid)
            && stood.typed == typed
            && stood.about == windows
            && since(stood.asked) < COUNTS_FOR
        {
            return Some(stood.shown.clone());
        }
        let open = look.open_files(server);
        let shown = if open.iter().any(|open| matches!(open, Open::Pipe(_))) {
            self.shown_by_apples(client, server, windows, look)
        } else {
            self.shown_by_name(client, server, windows, look)
        }?;
        let mut known = known();
        known.retain(|_, stood| since(stood.asked) < COUNTS_FOR);
        if since(typed) >= CALM {
            let stood = Stood {
                typed,
                about: windows.to_vec(),
                shown: shown.clone(),
                asked: now,
            };
            known.insert(client.pid, stood);
        }
        Some(shown)
    }

    /// From version 4.2 on it answers the one who asks, and nobody else sees it.
    fn shown_by_name(
        &self,
        client: &Client,
        server: u32,
        windows: &[String],
        look: &Look,
    ) -> Option<String> {
        let ask = |what: &str, from: &str| {
            let ask = self.question(server, &["-Q", "@echo", "-p", what], from, look)?;
            Some(look.ask(ask)?.trim().to_owned())
        };
        // Newer ones know the terminal of the window in view. (5.0 answers for that window, whichever
        // one asks.)
        let newer = ask("%T %+p", &client.terminal);
        if let Some((terminal, pid)) = newer.as_deref().and_then(|said| said.split_once(' '))
            && let Some(terminal) = terminal.strip_prefix("/dev/")
        {
            let is_it = |window: &&String| *window == terminal;
            return windows
                .iter()
                .find(is_it)
                .filter(|_| pid.trim().parse() == Ok(client.pid))
                .cloned();
        }
        let said = ask("%n %+p", &client.terminal)?;
        let (number, pid) = said.split_once(' ')?;
        if pid.trim().parse() != Ok(client.pid) {
            return None;
        }
        let has_it = |window: &&String| ask("%n", window).as_deref() == Some(number);
        one(windows.iter().filter(has_it)).cloned()
    }

    fn shown_by_apples(
        &self,
        client: &Client,
        server: u32,
        windows: &[String],
        look: &Look,
    ) -> Option<String> {
        let said = self.numbers(server, &client.terminal, windows, NUMBERS, look)?;
        let numbers: Vec<(&str, &str)> = said
            .lines()
            .filter_map(|line| line.split_once(' '))
            .collect();
        let is_own = |(terminal, _): &&(&str, &str)| *terminal == client.terminal;
        let (_, shown) = numbers.iter().find(is_own)?;
        let same = |both: &&(&str, &str)| !is_own(both) && both.1 == *shown;
        one(numbers.iter().filter(same)).map(|(terminal, _)| (*terminal).to_owned())
    }

    /// The numbers of windows as Apple's screen gives them: a line `<terminal> <number>` for
    /// `terminal` and each of `windows`.
    fn numbers(
        &self,
        server: u32,
        terminal: &str,
        windows: &[String],
        how: &str,
        look: &Look,
    ) -> Option<String> {
        let session = Session::of(server, look)?;
        let values = [
            ("@ID@", format!("{server}-{terminal}")),
            ("@DIR@", session.folder.to_str()?.to_owned()),
            (
                "@SCREEN@",
                look.system.program(server)?.to_str()?.to_owned(),
            ),
            ("@NAME@", session.whole),
            ("@TTY@", terminal.to_owned()),
            ("@WINDOWS@", windows.join(" ")),
            (
                "@OLD@",
                setting("hardcopydir", settings(server, look).as_deref()),
            ),
        ];
        let values: Vec<(&str, String)> = values
            .into_iter()
            .map(|(key, value)| (key, value.trim_matches('"').to_owned()))
            .collect();
        let values: Vec<(&str, &str)> = values
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        // The server has one setting for the folder: two who ask at a time would take each
        // other's answers.
        let turn = turn(server);
        let _mine = turn.lock().unwrap_or_else(PoisonError::into_inner);
        look.ask(Ask {
            whom: whom(server),
            program: PathBuf::from("/bin/sh"),
            args: vec![
                "-c".to_owned(),
                script(&how.replace("@HOW@", HOW), &values)?,
            ],
            env: Vec::new(),
            from: None,
        })
    }
}

/// A window whose own command is a certain program: it closes with the program, and the session
/// with its last window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in super::super) struct Window {
    /// What asks this server: its program, the folder of its session, and that one's whole name.
    pub program: String,
    pub folder: String,
    pub session: String,
    pub number: String,
    /// The first process in it.
    pub root: u32,
    /// The folder in which the server starts new windows.
    pub starts_in: String,
    /// The person's own keys for windows that have ended (`zombie`). Empty when there are none.
    pub zombie: String,
    /// A variable was given to the program on screen's own command line (`screen env A=b claude`).
    /// All others it has from the server, and so will the next one.
    pub given: bool,
}

/// The window in which `pid` was started as its own command, with nothing but the system's `login`
/// in between.
pub(in super::super) fn window_of(pid: u32, look: &Look) -> Option<Window> {
    let chain: Vec<u32> = std::iter::once(pid).chain(look.above(pid, 0)).collect();
    let is_server =
        |at: &u32| look.is_program(*at, Screen.programs()) && Screen.is_server(*at, look);
    let at = chain.iter().position(is_server)?;
    let server = chain[at];
    let below = &chain[..at];
    let root = *below.last()?;
    let own = below
        .iter()
        .skip(1)
        .all(|at| look.is_program(*at, &["login"]));
    if !own {
        return None;
    }
    let session = Session::of(server, look)?;
    let settings = settings(server, look);
    let terminal = look.terminal(root)?;
    let open = look.open_files(server);
    let number = if open.iter().any(|open| matches!(open, Open::Pipe(_))) {
        let said = Screen.numbers(server, terminal, &[], NUMBER_OF, look)?;
        said.lines().next()?.split_once(' ')?.1.to_owned()
    } else {
        let ask = Screen.question(server, &["-Q", "@echo", "-p", "%n"], terminal, look)?;
        look.ask(ask)?.trim().to_owned()
    };
    let (starts_in, _) = folder_and_start(server)?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(())?;
    Some(Window {
        program: look.system.program(server)?.to_str()?.to_owned(),
        folder: session.folder.to_str()?.to_owned(),
        session: session.whole,
        number,
        root,
        starts_in,
        zombie: setting("zombie", settings.as_deref()),
        given: look
            .args(server)?
            .split_whitespace()
            .any(|word| word == "env" || word.ends_with("/env")),
    })
}

/// Whether the screen that `pid` runs in has more windows than one, or more than one client. To
/// start a program again there means to close its window: only where that is all there is, nobody
/// else's can be meant.
pub(in super::super) fn is_crowded(pid: u32, look: &Look) -> bool {
    let is_server =
        |at: &u32| look.is_program(*at, Screen.programs()) && Screen.is_server(*at, look);
    let Some(server) = look.above(pid, 0).find(is_server) else {
        return false;
    };
    let windows = look.children(server).iter();
    let windows = windows.filter(|at| look.terminal(**at).is_some()).count();
    let clients = look.processes.keys().filter(|at| {
        let Some(terminal) = look.terminal(**at) else {
            return false;
        };
        look.is_program(**at, Screen.programs())
            && look.server_of(
                &Screen,
                &Client {
                    pid: **at,
                    terminal: terminal.to_owned(),
                    args: "".into(),
                    seen: super::Seen::default(),
                },
            ) == Some(server)
    });
    windows > 1 || clients.count() > 1
}

/// The file with the person's settings: `-c FILE`, else what a variable says; `None` for the usual
/// one.
fn settings(server: u32, look: &Look) -> Option<String> {
    let args = look.args(server)?;
    let mut words = args.split_whitespace().skip_while(|word| *word != "-c");
    words.nth(1).map(str::to_owned).or_else(|| {
        let windows = look.children(server).iter();
        let mut inside = windows
            .flat_map(|window| look.places(*window))
            .flat_map(|place| place.inside);
        inside.find_map(|pid| look.system.variable(pid, "SCREENRC"))
    })
}

/// What a line of the person's settings says, as it stands there.
fn setting(name: &str, file: Option<&str>) -> String {
    let usual = || dirs::home_dir().map(|home| home.join(".screenrc"));
    let file = file.map(PathBuf::from).or_else(usual);
    let text = file
        .and_then(|file| std::fs::read_to_string(file).ok())
        .unwrap_or_default();
    let line = |line: &str| {
        let (said, value) = line.trim_start().split_once(char::is_whitespace)?;
        (said == name).then(|| value.trim().to_owned())
    };
    text.lines().filter_map(line).last().unwrap_or_default()
}

/// Whoever asks this server for numbers waits for this.
fn turn(server: u32) -> Arc<Mutex<()>> {
    static TURNS: Mutex<BTreeMap<u32, Arc<Mutex<()>>>> = Mutex::new(BTreeMap::new());
    let mut turns = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
    turns.retain(|_, turn| Arc::strong_count(turn) > 1);
    turns.entry(server).or_default().clone()
}

/// While one question to a server waits, no other is asked.
fn whom(server: u32) -> String {
    format!("screen {server}")
}

/// Apple's screen cannot be asked, but names a hard copy after the number of its window. It says so
/// on the person's screen when it cannot write one: the folder stays for as long as the server
/// runs, which may be busy and write late.
const HOW: &str = r##"
    umask 077; d="${HOME:?}/.varp/screen/@ID@"; mkdir -p "$d" || exit 0;
    clear() { rm -f "${d:?}/probe" "${d:?}"/hardcopy.*; };
    ask() { SCREENDIR="@DIR@" "@SCREEN@" -S "@NAME@" -X "$@" > /dev/null 2>&1; };
    there() { i=0; while [ $i -lt 50 ]; do for f in "$d"/$1; do [ -e "$f" ] && return 0; done; i=$((i+1)); sleep 0.01; done; return 1; };
    number() { ask hardcopy < "/dev/$1"; there "hardcopy.*" && for f in "$d"/hardcopy.*; do echo "$1 ${f##*.}"; done; clear; };
    clear
"##;

/// For a client and windows. The first copy is empty while a list is in front; then a second
/// question would be answered on the screen. The setting for the folder cannot be asked: what the
/// person's file says is put back.
const NUMBERS: &str = r##"
    @HOW@; ask hardcopy "$d/probe" < "/dev/@TTY@";
    there probe && sleep 0.02 && [ -s "$d/probe" ] || { clear; exit 0; };
    ask hardcopydir "$d" < "/dev/@TTY@";
    for t in "@TTY@" @WINDOWS@; do number "$t"; done;
    ask hardcopydir "@OLD@" < "/dev/@TTY@"
"##;

/// For the window with this terminal.
const NUMBER_OF: &str = r##"
    @HOW@; ask hardcopydir "$d" < "/dev/@TTY@"; number "@TTY@"; ask hardcopydir "@OLD@" < "/dev/@TTY@"
"##;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_typed_instead() {
        let kept = Kept {
            by: "screen",
            name: "api".to_owned(),
            back: "SCREENDIR=/s screen -d -r 22.api".to_owned(),
            server: Some(22),
        };
        let instead = |line: &str| {
            let words: Vec<&str> = line.split_whitespace().skip(1).collect();
            Screen.instead(&words, &kept)
        };
        // Each of these makes another session the next time.
        for line in [
            "screen",
            "screen -S api",
            "screen -S draw claude -r",
            "screen -Sdraw",
            "screen -U -t x vim",
            "screen -c rc -S x",
        ] {
            assert_eq!(instead(line).as_ref(), Some(&kept.back), "{line}");
        }
        // These take one that is free: this one is named, and how they attach stays.
        let taken = Some("SCREENDIR=/s screen -d -r 22.api");
        assert_eq!(instead("screen -d -r").as_deref(), taken);
        for line in ["screen -r", "screen -x"] {
            let beside = Some("SCREENDIR=/s screen -x 22.api");
            assert_eq!(instead(line).as_deref(), beside, "{line}");
        }
        for line in [
            "screen -x api",
            "screen -r 22.api",
            "screen -d -R -S api claude",
            "screen -DRS api",
            "screen -ls",
            "screen -S api -X quit",
        ] {
            assert_eq!(instead(line), None, "{line}");
        }
    }
}
