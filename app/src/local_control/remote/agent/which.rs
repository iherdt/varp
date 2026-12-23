//! Which agent a pane shows. Asked here and nowhere else: for what the agent says of itself, for its
//! conversation and for the list of tabs alike.
//!
//! Its process decides, found from the pane down (through tmux and the like, see `keeper`). What an
//! agent draws on its screen is never needed for that: another version or theme draws other lines.

use super::super::keeper::{Look, Seen};
use super::super::sessions::{self, Record};
use super::{codex, live};

/// An agent on this computer.
pub(in super::super) enum Runs {
    /// One that reports itself, whatever it is.
    Live(Box<live::Report>),
    Codex(codex::Running),
    Claude(Box<Record>),
}

/// The agent in the pane with this shell. An agent that reports itself comes first: it knows best.
pub(in super::super) fn runs_here(
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    reports: &[live::Report],
) -> Option<Runs> {
    if let Some(report) = live::in_pane(look, shell, seen, reports) {
        return Some(Runs::Live(Box::new(report)));
    }
    if let Some(running) = codex::running(look, shell, seen) {
        return Some(Runs::Codex(running));
    }
    sessions::resolve(look, shell, seen).map(|record| Runs::Claude(Box::new(record)))
}
