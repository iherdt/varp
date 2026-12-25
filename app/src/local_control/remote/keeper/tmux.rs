//! tmux: one server for many sessions. It says which pane each of its clients shows.

use std::path::{Path, PathBuf};

use super::system::Ask;
use super::{Client, Keeper, Kept, Look, Shows, View, called, quoted, typed};

pub(super) struct Tmux;

/// Of each client: its terminal, the first process of the pane it shows, the server's process, the
/// session's id and name, and the title of the pane, last as it may hold anything. Then the first
/// process of every pane.
const CLIENTS_AND_PANES: [&str; 8] = [
    "list-clients",
    "-F",
    "c\t#{client_tty}\t#{pane_pid}\t#{pid}\t#{session_id}\t#{session_name}\t#{pane_title}",
    ";",
    "list-panes",
    "-a",
    "-F",
    "p\t#{pane_pid}",
];

#[derive(Debug, PartialEq)]
struct Row {
    pane: u32,
    server: Option<u32>,
    id: String,
    session: String,
    title: String,
}

/// The client on `terminal`. One that draws on no terminal (a program that manages sessions has
/// such) or on another one is not what the pane shows.
fn row(listing: &str, terminal: &str) -> Option<Row> {
    listing.lines().find_map(|line| {
        let mut parts = line.strip_prefix("c\t")?.splitn(6, '\t');
        if parts.next()?.trim_start_matches("/dev/") != terminal {
            return None;
        }
        Some(Row {
            pane: parts.next()?.parse().ok()?,
            server: parts.next()?.parse().ok(),
            id: parts.next()?.to_owned(),
            session: parts.next()?.to_owned(),
            title: parts.next().unwrap_or_default().trim().to_owned(),
        })
    })
}

fn panes(listing: &str) -> Vec<u32> {
    let pane = |line: &str| line.strip_prefix("p\t")?.trim().parse().ok();
    listing.lines().filter_map(pane).collect()
}

impl Tmux {
    fn question(program: PathBuf, server: &[String], whom: &str, question: &[&str]) -> Ask {
        let words = question.iter().map(|word| (*word).to_owned());
        Ask {
            whom: format!("tmux {whom}"),
            program,
            // Without a UTF-8 locale tmux writes the tabs between the fields as "_".
            args: std::iter::once("-u".to_owned())
                .chain(server.iter().cloned())
                .chain(words)
                .collect(),
            env: Vec::new(),
            from: None,
        }
    }

    fn kept(program: &str, server: &[String], pid: Option<u32>, id: &str, session: &str) -> Kept {
        let mut back = vec![program.to_owned()];
        back.extend(server.iter().map(|word| quoted(word)));
        // "-t=NAME" is that very name, and one word for every shell ("-t =NAME" is not, for zsh).
        // What follows a colon is a window and what follows a dot a pane, unless a colon at the end
        // says where the name ends. A name with a colon in it cannot be written at all, and "$5"
        // is always the session of that id.
        let has_no_name = session.contains(':') || session.starts_with('$');
        let target = match (has_no_name, session.contains('.')) {
            (true, _) => format!("-t {}", quoted(id)),
            (false, true) => format!("-t={}", quoted(&format!("{session}:"))),
            (false, false) => format!("-t={}", quoted(session)),
        };
        // Whoever goes back into a session takes it along ("-d"). Two terminals in one session share
        // its size, and it fits only one of them.
        back.extend(["attach".to_owned(), "-d".to_owned(), target]);
        Kept {
            by: "tmux",
            name: session.to_owned(),
            back: back.join(" "),
            server: pid,
        }
    }

    /// A question to the server with this process.
    fn at(server: u32, question: &[&str], look: &Look) -> Option<Ask> {
        let socket = look.address_of(server)?.to_str()?.to_owned();
        let program = binary(server, look)?;
        let leads = ["-S".to_owned(), socket.clone()];
        Some(Self::question(program, &leads, &socket, question))
    }
}

impl Keeper for Tmux {
    fn name(&self) -> &'static str {
        "tmux"
    }

    fn programs(&self) -> &[&'static str] {
        &["tmux"]
    }

    fn view(&self, client: &Client, look: &Look) -> Option<View> {
        let named = server_args(&client.args);
        let whom = named.join(" ");
        let listed = |server: &[String]| {
            let program = binary(client.pid, look)?;
            let listing = look.ask(Self::question(program, server, &whom, &CLIENTS_AND_PANES))?;
            Some((row(&listing, &client.terminal)?, panes(&listing)))
        };
        // Another way to name a server (TMUX_TMPDIR) is not in the command line, but its socket
        // is known. (Not asked while the first question still waits: it is for the same one.)
        let (found, panes) = listed(&named).or_else(|| {
            let socket = look.address_of(look.server_of(self, client)?)?;
            listed(&["-S".to_owned(), socket.to_str()?.to_owned()])
        })?;
        // A popup is no pane, and stands in front of one: somebody's, it is not said whose.
        let is_popup = |pid: &u32| look.terminal(*pid).is_some() && !panes.contains(pid);
        let children = found.server.map(|server| look.children(server));
        let popups = children
            .unwrap_or_default()
            .iter()
            .copied()
            .filter(is_popup);
        let windows: Vec<u32> = std::iter::once(found.pane).chain(popups).collect();
        Some(View {
            kept: Self::kept(
                &typed(client),
                &named,
                found.server,
                &found.id,
                &found.session,
            ),
            shows: match windows.as_slice() {
                [pane] => Shows::Window(*pane),
                _ => Shows::OneOf(windows),
            },
            title: Some(found.title),
        })
    }

    /// The pane, unless what the popup shows has its name on the screen.
    fn which(&self, _: &Client, view: &View, windows: &[u32], _: &Look) -> Option<u32> {
        let Shows::OneOf(all) = &view.shows else {
            return None;
        };
        all.first().copied().filter(|pane| windows.contains(pane))
    }

    fn sessions(&self, server: u32, look: &Look) -> Vec<Kept> {
        let question = ["list-sessions", "-F", "#{session_id}\t#{session_name}"];
        let ask = Self::at(server, &question, look);
        let names = ask.and_then(|ask| look.ask_now_and_then(ask));
        let names = names.unwrap_or_default();
        let program = called(server, "tmux", look);
        let leads = look.address_of(server).map(|socket| leads_to(&socket));
        let leads = leads.unwrap_or_default();
        names
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .map(|(id, name)| Self::kept(&program, &leads, Some(server), id, name))
            .collect()
    }

    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String> {
        let Some((command, options)) = command_of(words) else {
            return Some(kept.back.clone());
        };
        // Every command may be shortened.
        if command.len() > 2 && "new-session".starts_with(command) {
            let (or_attach, named) = options_of_new(options);
            let leads_there = or_attach && named.is_none_or(|name| names(name, kept));
            return (!leads_there).then(|| kept.back.clone());
        }
        if !"attach-session".starts_with(command) {
            return None;
        }
        // Without a name it takes the session that was used last. How it attaches is up to the
        // person who typed it: a second one beside another terminal stays that.
        let options = match options_of_attach(options) {
            Ok(options) => options,
            Err(name) if names(name, kept) => return None,
            Err(_) => return Some(kept.back.clone()),
        };
        let beside = kept.beside();
        Some(format!("{beside} {options}").trim_end().to_owned())
    }

    fn can_be_left(&self) -> bool {
        true
    }

    fn leave(&self, client: &Client, view: &View, look: &Look) -> Option<Ask> {
        let terminal = format!("/dev/{}", client.terminal);
        Self::at(view.kept.server?, &["detach-client", "-t", &terminal], look)
    }
}

/// The tmux a process was started from.
fn binary(pid: u32, look: &Look) -> Option<PathBuf> {
    let command = Path::new(&look.processes.get(&pid)?.1);
    if command.is_absolute() {
        return Some(command.to_owned());
    }
    let started_from = look.system.program(pid);
    started_from.or_else(|| look.system.installed("tmux"))
}

/// What leads to the server at `socket`: nothing for the usual one.
fn leads_to(socket: &Path) -> Vec<String> {
    let folder = socket.parent();
    let place = folder.and_then(Path::parent);
    let usual = folder
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("tmux-"))
        && place.is_some_and(|place| {
            ["/tmp", "/private/tmp"]
                .iter()
                .any(|tmp| place == Path::new(tmp))
        });
    let name = socket.file_name().and_then(|name| name.to_str());
    match (usual, name) {
        (true, Some("default")) => Vec::new(),
        (true, Some(name)) => vec!["-L".to_owned(), name.to_owned()],
        _ => vec!["-S".to_owned(), socket.to_string_lossy().into_owned()],
    }
}

/// Whether a target leads into that session. (Any does when none is asked about.)
fn names(target: &str, kept: &Kept) -> bool {
    let target = target.trim_matches(['\'', '"', '=']);
    let session = target.split([':', '.']).next().unwrap_or_default();
    kept.name.is_empty()
        || kept.name == target
        || kept.name == session
        || target.starts_with(['$', '@', '%'])
        || (!session.is_empty() && kept.name.starts_with(session))
}

/// Of `new-session`: whether it attaches when there is one (`-A`), and the session's name. What
/// follows the options is the program that runs in it.
fn options_of_new<'a>(words: &[&'a str]) -> (bool, Option<&'a str>) {
    let (mut or_attach, mut named) = (false, None);
    let mut words = words.iter();
    while let Some(flags) = words.next().and_then(|word| word.strip_prefix('-')) {
        for (at, flag) in flags.char_indices() {
            or_attach |= flag == 'A';
            if "ceFfnstxy".contains(flag) {
                let value = match &flags[at + 1..] {
                    "" => words.next().copied(),
                    value => Some(value),
                };
                if flag == 's' {
                    named = value;
                }
                break;
            }
        }
    }
    (or_attach, named)
}

/// The options of `attach`, but for a folder. When they name a session, that name.
fn options_of_attach<'a>(words: &[&'a str]) -> Result<String, &'a str> {
    let mut kept = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        let Some(flags) = word.strip_prefix('-') else {
            break;
        };
        if let Some(at) = flags.find(['t', 'c', 'f']) {
            let (plain, last) = flags.split_at(at);
            let value = match &last[1..] {
                "" => words.next().copied().unwrap_or_default(),
                value => value,
            };
            if last.starts_with('t') {
                return Err(value);
            }
            if !plain.is_empty() {
                kept.push(format!("-{plain}"));
            }
            if last.starts_with('f') {
                kept.push(format!("-f {value}"));
            }
        } else {
            kept.push((*word).to_owned());
        }
    }
    Ok(kept.join(" "))
}

/// How many words an option in front of tmux's command takes.
fn taken(option: &str) -> usize {
    let with_value = matches!(option, "-f" | "-c" | "-T" | "-L" | "-S");
    1 + usize::from(with_value)
}

/// tmux's own command and what follows it. `None` when there is none.
fn command_of<'a, 'b>(words: &'b [&'a str]) -> Option<(&'a str, &'b [&'a str])> {
    let mut at = 0;
    while let Some(word) = words.get(at) {
        if !word.starts_with('-') {
            return Some((word, &words[at + 1..]));
        }
        at += taken(word);
    }
    None
}

/// `-L name` or `-S path` (also written `-Lname`, `-Spath`) from a tmux command line.
fn server_args(command_line: &str) -> Vec<String> {
    let words: Vec<&str> = command_line.split_whitespace().skip(1).collect();
    let mut at = 0;
    while let Some(word) = words.get(at).filter(|word| word.starts_with('-')) {
        for flag in ["-L", "-S"] {
            if *word == flag {
                let value = words.get(at + 1);
                return value
                    .map(|value| vec![flag.to_owned(), (*value).to_owned()])
                    .unwrap_or_default();
            }
            if let Some(value) = word.strip_prefix(flag) {
                return vec![flag.to_owned(), value.to_owned()];
            }
        }
        at += taken(word);
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_server_a_client_talks_to() {
        let args = |line: &str| server_args(line).join(" ");
        assert_eq!(args("tmux attach -t WORK"), "");
        assert_eq!(
            args("/opt/homebrew/bin/tmux -L varptest new -s x"),
            "-L varptest"
        );
        assert_eq!(args("tmux -Lvarptest attach"), "-L varptest");
        assert_eq!(args("tmux -f /dev/null -S /tmp/s attach"), "-S /tmp/s");
        // An option of the command is none of tmux.
        assert_eq!(args("tmux new -L x"), "");
        let leads = |socket: &str| leads_to(Path::new(socket)).join(" ");
        assert_eq!(leads("/private/tmp/tmux-501/default"), "");
        assert_eq!(leads("/tmp/tmux-501/work"), "-L work");
        assert_eq!(
            leads("/var/x/tmux-501/default"),
            "-S /var/x/tmux-501/default"
        );
    }

    #[test]
    fn a_session_by_its_name() {
        let back = |name: &str| Tmux::kept("tmux", &[], None, "$4", name).back;
        assert_eq!(back("api"), "tmux attach -d -t=api");
        assert_eq!(back("my work"), "tmux attach -d -t='my work'");
        // A pane "ai" of a session "11x" would be looked for, and a window "b" of "a".
        assert_eq!(back("11x.ai"), "tmux attach -d -t=11x.ai:");
        assert_eq!(back("a:b"), "tmux attach -d -t '$4'");
        assert_eq!(back("$5"), "tmux attach -d -t '$4'");
    }

    #[test]
    fn what_is_typed_instead() {
        let kept = Tmux::kept("tmux", &[], None, "$4", "api");
        let instead = |line: &str| {
            let words: Vec<&str> = line.split_whitespace().skip(1).collect();
            Tmux.instead(&words, &kept)
        };
        // Each of these makes another session the next time.
        for line in [
            "tmux",
            "tmux -L x",
            "tmux new",
            "tmux -u new-session -s x",
            "tmux new-s -d",
        ] {
            assert_eq!(
                instead(line).as_deref(),
                Some("tmux attach -d -t=api"),
                "{line}"
            );
        }
        for line in [
            "tmux a -t api",
            "tmux attach -dtapi",
            "tmux attach -t =ap",
            "tmux new -A -s api",
            "tmux new -As api vim",
            "tmux ls",
        ] {
            assert_eq!(instead(line), None, "{line}");
        }
        // Another one than the pane was in at last; and an "-A" of the program in it.
        for line in ["tmux a -t web", "tmux new -A -s web", "tmux new ssh -A box"] {
            assert_eq!(
                instead(line).as_deref(),
                Some("tmux attach -d -t=api"),
                "{line}"
            );
        }
        // These take the one that was used last. How they attach stays.
        let with = |options: &str| Some(format!("tmux attach -t=api{options}"));
        assert_eq!(instead("tmux attach"), with(""));
        assert_eq!(instead("tmux -L x a -d"), with(" -d"));
        assert_eq!(
            instead("tmux at -dr -c /tmp -f read-only"),
            with(" -dr -f read-only")
        );
    }
}
