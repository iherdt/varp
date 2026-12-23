//! zellij: one server for each session, with tabs and panes. It says which pane each of its
//! clients shows, by a number that every program in the pane finds in its environment.

use std::path::PathBuf;

use super::system::Ask;
use super::{Client, Keeper, Kept, Look, Seen, Shows, View, called, quoted, typed};

pub(super) struct Zellij;

/// Where the sockets are, beginning with the folder that zellij is told (`ZELLIJ_SOCKET_DIR`), and
/// the session: `<folder>/contract_version_1/79a520b4815f`. In older versions its file is its name.
struct Session {
    folder: PathBuf,
    name: String,
}

impl Session {
    fn of(server: u32, look: &Look) -> Option<Self> {
        let address = look.address_of(server)?;
        let file = address.file_name()?.to_str()?;
        let version = address.parent()?;
        let folder = match version
            .file_name()?
            .to_str()?
            .starts_with("contract_version_")
        {
            true => version.parent()?,
            false => version,
        };
        // What the session is called now stands in a file that the server keeps up to date.
        let kept_in = ["org.Zellij-Contributors.Zellij", "zellij"]
            .into_iter()
            .filter_map(|own| {
                let about = dirs::cache_dir()?.join(own).join(version.file_name()?);
                let about = about
                    .join("session_info")
                    .join(file)
                    .join("session-metadata.kdl");
                look.system.read(&about)
            });
        let named = |text: String| {
            let line = text
                .lines()
                .find_map(|line| line.trim().strip_prefix("name \"").map(str::to_owned));
            line?.strip_suffix('"').map(str::to_owned)
        };
        let name = kept_in.filter_map(named).next();
        Some(Self {
            folder: folder.to_owned(),
            name: name.unwrap_or_else(|| file.to_owned()),
        })
    }

    /// `ZELLIJ_SOCKET_DIR=... ` where zellij would not look for it by itself.
    fn in_front(&self) -> String {
        let last = self.folder.file_name().and_then(|name| name.to_str());
        match last.is_some_and(|name| name == "zellij" || name.starts_with("zellij-")) {
            true => String::new(),
            false => format!(
                "ZELLIJ_SOCKET_DIR={} ",
                quoted(&self.folder.to_string_lossy())
            ),
        }
    }

    fn kept(&self, program: &str, server: u32) -> Kept {
        Kept {
            by: "zellij",
            name: self.name.clone(),
            back: format!("{}{program} attach {}", self.in_front(), quoted(&self.name)),
            server: Some(server),
        }
    }

    fn question(&self, server: u32, what: &str, look: &Look) -> Option<Ask> {
        let words = ["--session", &self.name, "action", what];
        Some(Ask {
            whom: format!("zellij {server}"),
            program: look.system.program(server)?,
            args: words.map(str::to_owned).to_vec(),
            env: vec![("ZELLIJ_SOCKET_DIR", self.folder.to_str()?.to_owned())],
            from: None,
        })
    }
}

/// The number of the pane that all clients show. `None` when they show several: it is not said
/// which client is on which terminal.
fn pane_in_view(listing: &str) -> Option<&str> {
    let pane = |line: &'_ str| line.split_whitespace().nth(1).map(str::to_owned);
    let mut all: Vec<String> = listing.lines().skip(1).filter_map(pane).collect();
    all.dedup();
    let [only] = all.as_slice() else {
        return None;
    };
    let at = listing.find(only.as_str())?;
    listing[at..at + only.len()].strip_prefix("terminal_")
}

impl Zellij {
    /// How many clients show the sessions of this server.
    fn clients(&self, server: u32, look: &Look) -> usize {
        let is_client = |pid: &&u32| {
            let Some(terminal) = look.terminal(**pid) else {
                return false;
            };
            let client = Client {
                pid: **pid,
                terminal: terminal.to_owned(),
                args: "".into(),
                seen: Seen::default(),
            };
            look.is_program(**pid, self.programs()) && look.server_of(self, &client) == Some(server)
        };
        look.processes.keys().filter(is_client).count()
    }
}

impl Keeper for Zellij {
    fn name(&self) -> &'static str {
        "zellij"
    }

    fn programs(&self) -> &[&'static str] {
        &["zellij"]
    }

    fn view(&self, client: &Client, look: &Look) -> Option<View> {
        let server = look.server_of(self, client)?;
        let session = Session::of(server, look)?;
        let in_pane = |pid: &u32| look.terminal(*pid).is_some();
        let panes = look.children(server).iter().copied().filter(in_pane);
        let panes: Vec<u32> = panes.collect();
        Some(View {
            kept: session.kept(&typed(client), server),
            shows: match panes.as_slice() {
                [] => Shows::Nothing,
                [only] => Shows::Window(*only),
                _ => Shows::OneOf(panes),
            },
            title: None,
        })
    }

    fn which(&self, _: &Client, view: &View, panes: &[u32], look: &Look) -> Option<u32> {
        let server = view.kept.server?;
        let session = Session::of(server, look)?;
        let listing = look.ask(session.question(server, "list-clients", look)?)?;
        let shown = pane_in_view(&listing)?;
        // macOS does not tell the environment of its own programs (zsh), but that of an agent.
        let is_it = |pane: &&u32| {
            let mut inside = look
                .places(**pane)
                .into_iter()
                .flat_map(|place| place.inside);
            inside.any(|pid| look.system.variable(pid, "ZELLIJ_PANE_ID").as_deref() == Some(shown))
        };
        panes.iter().find(is_it).copied()
    }

    fn sessions(&self, server: u32, look: &Look) -> Vec<Kept> {
        let program = called(server, "zellij", look);
        let session = Session::of(server, look);
        let kept = session.map(|session| session.kept(&program, server));
        kept.into_iter().collect()
    }

    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String> {
        const COMMANDS: [&str; 2] = ["attach", "a"];
        const WITH_VALUE: [&str; 12] = [
            "-l",
            "--layout",
            "-n",
            "--new-session-with-layout",
            "-c",
            "--config",
            "--config-dir",
            "--data-dir",
            "--max-panes",
            "-s",
            "--session",
            "--server",
        ];
        let mut words = words.iter();
        while let Some(word) = words.next() {
            if WITH_VALUE.contains(word) {
                words.next();
            } else if COMMANDS.contains(word) {
                let named = words.find(|word| !word.starts_with('-'));
                // Without a name it takes the only one there is, and asks where there are several.
                let is_its =
                    named.is_some_and(|name| kept.name.starts_with(name.trim_matches(['\'', '"'])));
                return (!is_its).then(|| kept.back.clone());
            } else if !word.starts_with('-') {
                return None;
            }
        }
        Some(kept.back.clone())
    }

    fn can_be_left(&self) -> bool {
        true
    }

    /// It takes off the client that somebody typed into last, and nobody (without a word) when there
    /// was no key since the client came. The release of the Caps Lock key counts as one.
    fn before_leaving(&self) -> Option<&'static str> {
        Some("\u{1b}[57358;1:3u")
    }

    /// It does not let it be chosen which client is taken off.
    fn leave(&self, _: &Client, view: &View, look: &Look) -> Option<Ask> {
        let server = view.kept.server?;
        let session = Session::of(server, look)?;
        (self.clients(server, look) == 1).then(|| session.question(server, "detach", look))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pane_in_view() {
        let listing = |rows: &[&str]| {
            let rows: String = rows.iter().map(|row| format!("\n{row}")).collect();
            format!("CLIENT_ID  ZELLIJ_PANE_ID RUNNING_COMMAND{rows}")
        };
        assert_eq!(
            pane_in_view(&listing(&[
                "1          terminal_12     claude --name terminal_3"
            ])),
            Some("12")
        );
        assert_eq!(
            pane_in_view(&listing(&["1 terminal_2 a", "5 terminal_2 a"])),
            Some("2")
        );
        // Two people, two panes; a panel of zellij's own; nobody.
        for other in [
            &["1 terminal_2 a", "5 terminal_3 b"][..],
            &["1 plugin_4 zellij:configuration"],
            &[],
        ] {
            assert_eq!(pane_in_view(&listing(other)), None, "{other:?}");
        }
    }

    #[test]
    fn what_is_typed_instead() {
        let kept = Kept {
            by: "zellij",
            name: "api".to_owned(),
            back: "zellij attach api".to_owned(),
            server: Some(22),
        };
        let instead = |line: &str| {
            let words: Vec<&str> = line.split_whitespace().skip(1).collect();
            Zellij.instead(&words, &kept)
        };
        for line in [
            "zellij",
            "zellij -s api",
            "zellij --layout dev -s api",
            "zellij attach",
            "zellij attach -c web",
        ] {
            assert_eq!(instead(line).as_ref(), Some(&kept.back), "{line}");
        }
        for line in [
            "zellij attach api",
            "zellij a api",
            "zellij attach --create api",
            "zellij ls",
        ] {
            assert_eq!(instead(line), None, "{line}");
        }
    }

    #[test]
    fn a_folder_that_zellij_would_not_look_in() {
        let front = |folder: &str| {
            Session {
                folder: folder.into(),
                name: "api".into(),
            }
            .kept("zellij", 1)
            .back
        };
        assert_eq!(front("/var/folders/x/T/zellij-501"), "zellij attach api");
        assert_eq!(front("/run/user/501/zellij"), "zellij attach api");
        assert_eq!(
            front("/tmp/zjv"),
            "ZELLIJ_SOCKET_DIR=/tmp/zjv zellij attach api"
        );
    }
}
