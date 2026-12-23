//! Keepers that hold one program for each session: what the client shows is that program. The
//! system says which server a client is connected to; none of these is ever asked anything
//! (abduco redraws when somebody connects).

use super::{Client, Keeper, Kept, Look, Shows, View, called, quoted, typed};

pub(super) struct Single {
    names: [&'static str; 1],
    back: Back,
    /// What stands in a command that makes a session each time, or fails when there is one.
    makes: &'static str,
}

/// What follows the program's name to be in the session again.
enum Back {
    /// `-a <socket>`
    Socket,
    /// `attach <name>`
    Name,
}

const fn keeper(name: &'static str, back: Back, makes: &'static str) -> Single {
    let names = [name];
    Single { names, back, makes }
}

pub(super) static DTACH: Single = keeper("dtach", Back::Socket, "-c");
pub(super) static ABDUCO: Single = keeper("abduco", Back::Socket, "-c");
pub(super) static ZMX: Single = keeper("zmx", Back::Name, "");
pub(super) static ATCH: Single = keeper("atch", Back::Name, "new");
pub(super) static BOO: Single = keeper("boo", Back::Name, "new");

impl Single {
    fn kept(&self, program: &str, server: u32, look: &Look) -> Option<Kept> {
        let address = look.address_of(server)?;
        let name = address.file_name()?.to_str()?;
        let name = name.strip_suffix(".sock").unwrap_or(name);
        // abduco puts the computer's name behind it.
        let name = match self.names[0] {
            "abduco" => name.split('@').next().unwrap_or(name),
            _ => name,
        };
        let back = match self.back {
            Back::Socket => format!("{program} -a {}", quoted(address.to_str()?)),
            Back::Name => format!("{program} attach {}", quoted(name)),
        };
        Some(Kept {
            by: self.names[0],
            name: name.to_owned(),
            back,
            server: Some(server),
        })
    }
}

impl Keeper for Single {
    fn name(&self) -> &'static str {
        self.names[0]
    }

    fn programs(&self) -> &[&'static str] {
        &self.names
    }

    fn view(&self, client: &Client, look: &Look) -> Option<View> {
        let server = look.server_of(self, client)?;
        Some(View {
            kept: self.kept(&typed(client), server, look)?,
            shows: match look.children(server) {
                [only] => Shows::Window(*only),
                _ => Shows::Nothing,
            },
            title: None,
        })
    }

    fn sessions(&self, server: u32, look: &Look) -> Vec<Kept> {
        let program = called(server, self.names[0], look);
        self.kept(&program, server, look).into_iter().collect()
    }

    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String> {
        let makes_one = !self.makes.is_empty() && words.first() == Some(&self.makes);
        makes_one.then(|| kept.back.clone())
    }
}
