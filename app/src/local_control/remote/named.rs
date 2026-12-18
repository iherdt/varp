//! Sessions by their name, whether they run or not, and when each last did
//! something.
//!
//! A tab that shows no session may still be the tab of one: it carries the
//! session's name, and the session has ended or runs where this tab does not
//! show it. What links the two is the name alone, and the name is taken from
//! what the agent itself keeps, never from somebody's own scripts:
//!
//! - a session that runs says its name in its record;
//! - Claude Code writes the name a person gave a session into the file of its
//!   conversation (`custom-title`), again and again, so that the end of the
//!   file has it. The time of the last line that carries one is when the
//!   session last did something.
//!
//! Conversations are files that only grow, so what was read from one stands
//! until the file changes, and the folders are looked through again at the
//! earliest after [`SAVED_FRESH`].

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use chrono::DateTime;
use memchr::memmem;

use super::agent::millis;
use super::sessions;

/// How long the conversations found on this Mac answer the next question too.
const SAVED_FRESH: Duration = Duration::from_secs(60);

/// How much of the end of a conversation is read for its name.
const END: u64 = 256 * 1024;
/// And how much when the name is not in there.
const LONG_END: u64 = 4 * 1024 * 1024;

/// No more conversations than this are looked at, the newest first.
const MOST: usize = 4000;

const TITLE: &[u8] = b"\"customTitle\":";
const TIME: &[u8] = b"\"timestamp\":\"";

/// What the end of a conversation says: the name, and when its last line
/// with a time was written (milliseconds since 1970).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Said {
    pub name: String,
    pub at: Option<u64>,
}

/// Reads `text`, the end of a conversation. `None` when it carries no name.
pub(super) fn said(text: &[u8]) -> Option<Said> {
    let name = memmem::rfind_iter(text, TITLE).find_map(|at| string_at(&text[at + TITLE.len()..]));
    let name = name.filter(|name| !name.is_empty())?;
    let at = memmem::rfind_iter(text, TIME).find_map(|at| {
        let rest = &text[at + TIME.len()..];
        let end = memchr::memchr(b'"', rest)?;
        let time = std::str::from_utf8(&rest[..end]).ok()?;
        let time = DateTime::parse_from_rfc3339(time).ok()?;
        u64::try_from(time.timestamp_millis()).ok()
    });
    Some(Said { name, at })
}

/// The JSON string `text` starts with, after blanks.
fn string_at(text: &[u8]) -> Option<String> {
    let start = text.iter().position(|b| !b.is_ascii_whitespace())?;
    let text = &text[start..];
    if text.first() != Some(&b'"') {
        return None;
    }
    let mut end = 1;
    loop {
        match text.get(end)? {
            b'\\' => end += 2,
            b'"' => break,
            _ => end += 1,
        }
    }
    serde_json::from_slice(&text[..=end]).ok()
}

fn end_of(path: &Path, bytes: u64) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(bytes)))
        .ok()?;
    let mut text = Vec::new();
    file.take(bytes).read_to_end(&mut text).ok()?;
    Some(text)
}

/// A conversation's file as it was when it was read, and what it said.
type Read = (SystemTime, u64, Option<Said>);

fn read(path: &Path, modified: SystemTime, size: u64) -> Read {
    let mut found = end_of(path, END).and_then(|text| said(&text));
    if found.is_none() && size > END {
        found = end_of(path, LONG_END).and_then(|text| said(&text));
    }
    if let Some(found) = &mut found {
        // A file whose end has no line with a time was at least written then.
        found.at = found.at.or_else(|| Some(millis(modified)));
    }
    (modified, size, found)
}

/// The conversations kept on this Mac that carry a name: the name, and when
/// the session last did something. One name may come more than once.
pub(super) fn saved(home: &Path) -> Vec<(String, u64)> {
    type Known = (Option<Instant>, HashMap<PathBuf, Read>, Vec<(String, u64)>);
    static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
    let Ok(mut known) = KNOWN.lock() else {
        return Vec::new();
    };
    let (looked, files, answer) = known.get_or_insert_with(Default::default);
    if looked.is_some_and(|at| at.elapsed() < SAVED_FRESH) {
        return answer.clone();
    }
    let mut there: Vec<(SystemTime, u64, PathBuf)> = sessions::folders(home)
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder.join("projects")).ok())
        .flatten()
        .flatten()
        .filter_map(|project| std::fs::read_dir(project.path()).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .filter_map(|path| {
            let meta = std::fs::metadata(&path).ok()?;
            Some((meta.modified().ok()?, meta.len(), path))
        })
        .collect();
    there.sort_by_key(|found| std::cmp::Reverse(found.0));
    there.truncate(MOST);
    let mut now = HashMap::with_capacity(there.len());
    for (modified, size, path) in there {
        let read = match files.remove(&path) {
            Some(read) if read.0 == modified && read.1 == size => read,
            _ => read(&path, modified, size),
        };
        now.insert(path, read);
    }
    *files = now;
    *answer = files
        .values()
        .filter_map(|(_, _, said)| said.as_ref())
        .filter_map(|said| Some((said.name.clone(), said.at?)))
        .collect();
    *looked = Some(Instant::now());
    answer.clone()
}

/// The newest time for every name.
pub(super) fn newest(all: impl IntoIterator<Item = (String, u64)>) -> HashMap<String, u64> {
    let mut found: HashMap<String, u64> = HashMap::new();
    for (name, at) in all {
        if name.is_empty() || at == 0 {
            continue;
        }
        let known = found.entry(name).or_default();
        *known = (*known).max(at);
    }
    found
}

#[cfg(test)]
#[path = "named_tests.rs"]
mod tests;
