//! Claude Code's own background sessions. A supervisor runs each as a process of its own (a job);
//! a `claude` in a pane shows one of them, or the list of all ("agent view"). A conversation gets
//! there with one key: the left arrow at an empty prompt. The process in the pane goes on, and so
//! does its record, with the conversation as it was when it left.

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::Value;

use super::super::sessions::Record;
use super::{Client, Keeper, Kept, Look, Shows, View};

pub(super) const NAME: &str = "claude";

pub(super) struct Jobs;

/// The processes that show a job, as each writes down while it does. (One that was killed leaves
/// that behind; its process does not run.)
pub(super) fn attached(folders: &[PathBuf]) -> HashSet<u32> {
    let journals = folders
        .iter()
        .map(|folder| folder.join("daemon/attach-journal"));
    let entries = journals.filter_map(|folder| std::fs::read_dir(folder).ok());
    let read = entries
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read(entry.path()).ok());
    read.filter_map(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter_map(|journal| u32::try_from(journal["pid"].as_u64()?).ok())
        .collect()
}

fn kept(job: &Record) -> Option<Kept> {
    Some(Kept {
        by: NAME,
        name: job.name.clone(),
        // The id is read from a file that other programs can write: typed as one word.
        back: format!("claude attach {}", super::quoted(job.job.as_deref()?)),
        server: None,
    })
}

impl Keeper for Jobs {
    fn name(&self) -> &'static str {
        NAME
    }

    fn programs(&self) -> &[&'static str] {
        &["claude"]
    }

    fn is_server(&self, pid: u32, look: &Look) -> bool {
        look.terminal(pid).is_none()
            && look
                .args(pid)
                .is_some_and(|args| args.contains(" daemon run"))
    }

    fn view(&self, client: &Client, look: &Look) -> Option<View> {
        let own = look.records.iter().find(|record| record.pid == client.pid);
        if own.is_some_and(|record| record.parked.is_none()) {
            return None; // a session of its own
        }
        let of = |job: &Record, shows: Shows| {
            Some(View {
                kept: kept(job)?,
                shows,
                title: None,
            })
        };
        if look.attached.contains(&client.pid) {
            let job = shown(client, look)?;
            return of(job, Shows::Window(job.pid));
        }
        // At the list. A line typed there begins a new session.
        let parked = own?.parked.as_ref();
        let job = look
            .records
            .iter()
            .find(|record| record.job.as_ref() == parked)?;
        of(job, Shows::Nothing)
    }

    fn sessions(&self, _: u32, look: &Look) -> Vec<Kept> {
        let jobs = look.records.iter().filter(|record| !record.spare);
        jobs.filter_map(kept).collect()
    }

    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String> {
        const GO_ON: [&str; 6] = [
            "attach",
            "-r",
            "--resume",
            "-c",
            "--continue",
            "--session-id",
        ];
        let goes_on = |word: &&str| GO_ON.contains(&word.split('=').next().unwrap_or(word));
        (!words.iter().any(goes_on)).then(|| kept.back.clone())
    }
}

/// The job that a client shows: the one that the title of its terminal or the border of its prompt
/// names, or that it was started for. When neither tells it, it is not known: what is typed there
/// would go to somebody else.
fn shown<'a>(client: &Client, look: &'a Look) -> Option<&'a Record> {
    let watched: Vec<&Record> = look
        .records
        .iter()
        .filter(|record| record.job.is_some() && !record.unwatched && !record.spare)
        .filter(|record| look.processes.contains_key(&record.pid))
        .collect();
    let mut words = client
        .args
        .split_whitespace()
        .skip_while(|word| *word != "attach");
    let started_for = words.nth(1);
    let is_its = |record: &&&Record| started_for.is_some() && record.job.as_deref() == started_for;
    // "✳ NAME", with a mark that turns while it works.
    let title = client
        .seen
        .title
        .trim_start_matches(|c: char| !c.is_alphanumeric())
        .trim();
    let is_named = |record: &&&Record| {
        !record.name.is_empty()
            && (record.name == title || Some(&record.name) == client.seen.named.as_ref())
    };
    let named: Vec<&&Record> = watched.iter().filter(is_named).collect();
    match named.as_slice() {
        [only] => Some(**only),
        [] => watched.iter().find(is_its).copied(),
        several => several
            .iter()
            .find(|record| is_its(record))
            .map(|record| **record),
    }
}
