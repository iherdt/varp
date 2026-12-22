//! tmux: one server for many sessions. It says which pane each of its clients shows.

use std::path::{Path, PathBuf};

use super::system::Ask;
use super::{Client, Keeper, Kept, Look, Shows, View, called, quoted, typed};

pub(super) struct Tmux;

/// Of each client: its terminal, the first process of the pane it shows, the server's process, the
/// session, and the title of the pane, last as it may hold anything. Then the first process of
/// every pane.
const CLIENTS_AND_PANES: [&str; 8] = [
    "list-clients",
    "-F",
    "c\t#{client_tty}\t#{pane_pid}\t#{pid}\t#{session_name}\t#{pane_title}",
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
    session: String,
    title: String,
}

/// The client on `terminal`. One that draws on no terminal (a program that manages sessions has
/// such) or on another one is not what the pane shows.
fn row(listing: &str, terminal: &str) -> Option<Row> {
    listing.lines().find_map(|line| {
        let mut parts = line.strip_prefix("c\t")?.splitn(5, '\t');
        if parts.next()?.trim_start_matches("/dev/") != terminal {
            return None;
        }
        Some(Row {
            pane: parts.next()?.parse().ok()?,
            server: parts.next()?.parse().ok(),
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
            args: server.iter().cloned().chain(words).collect(),
            env: Vec::new(),
            from: None,
        }
    }

    fn kept(program: &str, server: &[String], pid: Option<u32>, session: &str) -> Kept {
        let mut back = vec![program.to_owned()];
        back.extend(server.iter().map(|word| quoted(word)));
        // "-t=NAME" is that very name, and one word for every shell ("-t =NAME" is not, for zsh).
        back.extend(["attach".to_owned(), format!("-t={}", quoted(session))]);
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
            kept: Self::kept(typed(client), &named, found.server, &found.session),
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
        let ask = Self::at(server, &["list-sessions", "-F", "#{session_name}"], look);
        let names = ask.and_then(|ask| look.ask(ask)).unwrap_or_default();
        let program = called(server, "tmux", look);
        let leads = look.address_of(server).map(|socket| leads_to(&socket));
        let leads = leads.unwrap_or_default();
        let kept = |name| Self::kept(&program, &leads, Some(server), name);
        names
            .lines()
            .filter(|name| !name.is_empty())
            .map(kept)
            .collect()
    }

    fn makes_one(&self, words: &[&str]) -> bool {
        let Some((command, options)) = command_of(words) else {
            return true;
        };
        // Every command may be shortened.
        let is_new = command.len() > 2 && "new-session".starts_with(command);
        let or_attach = |word: &&str| {
            word.strip_prefix('-')
                .is_some_and(|flags| !flags.starts_with('-') && flags.contains('A'))
        };
        is_new && !options.iter().any(or_attach)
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
    fn a_command_that_makes_a_session_each_time() {
        let makes =
            |line: &str| Tmux.makes_one(&line.split_whitespace().skip(1).collect::<Vec<_>>());
        for line in [
            "tmux",
            "tmux -L x",
            "tmux new",
            "tmux -u new-session -s x",
            "tmux new-s -d",
        ] {
            assert!(makes(line), "{line}");
        }
        for line in [
            "tmux attach",
            "tmux a -t x",
            "tmux new -A -s x",
            "tmux new -As x",
            "tmux ls",
            "tmux -L x attach -d",
        ] {
            assert!(!makes(line), "{line}");
        }
    }
}
