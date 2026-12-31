//! Reads a Claude Code session file as a conversation.
//!
//! Claude Code appends one JSON object per line to
//! `~/.claude/projects/<project>/<session id>.jsonl`. A remote client that
//! shows an agent's tab as a conversation needs far less than is in there: what
//! the person sent, what the agent answered, and the steps in between by name.
//! This module turns lines of that file into such items. It only reads.
//!
//! Items, as JSON objects:
//!
//! ```text
//! {"t":"user","id":..,"text":..,"images":n,"sizes":[[w,h],null]}
//!     what the person sent
//!     (with `lead` when it is the words that make a session lead, `true`, or those that end
//!     it, `false`; see `agent::leads`)
//! {"t":"text","id":..,"text":..}              the agent's words (Markdown)
//!     (`user`, `text` and `note` also carry `at`, the time of their record,
//!     when the file has one)
//! {"t":"tool","id":..,"name":..,"label":..}   a step the agent takes
//!     (with `files`, their paths, when it reads or changes some)
//! {"t":"done","id":..,"error":bool}           that step has ended
//!     (with `images` and `sizes` when it looked at pictures)
//! {"t":"note","id":..,"text":..}              a line about the session
//! {"t":"meta","model":..,"effort":..,"tokens":n}
//! {"t":"rewind","id":..,"after":..}           the conversation went back
//! ```
//!
//! A session file only grows. When the person restores the conversation to an
//! earlier point (or stops a message and sends it again), the next message is
//! written with that earlier record as its parent, and what came after the
//! parent is no longer part of the conversation. `rewind` says so: every item
//! after the one with the id `after` is gone (all of them when `after` is
//! null or not among the items a client has).

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::agent::{LEAD, UNLEAD};
use super::sessions;

/// How far back from the end of the file the history is read.
const HISTORY_BYTES: u64 = 6_000_000;

/// Items of that history a client is sent.
const HISTORY_ITEMS: usize = 160;

/// Items of an earlier part of the history a client is sent at a time.
const EARLIER_ITEMS: usize = 120;

/// How many stretches of [`HISTORY_BYTES`] one look for an earlier part goes
/// back at most when it finds none of the conversation in them (pictures and
/// bookkeeping fill megabytes of a session file).
const EARLIER_LOOKS: usize = 12;

/// A place a client is given as `earlier` and asks `chat.earlier` with is a
/// place in a file in its lower [`PLACE_BITS`] bits, and above them how many
/// sessions back that file is: 0 is the session itself, 1 the session it
/// continues (see [`origin`]), and so on. A client only passes it back.
const PLACE_BITS: u32 = 40;

/// How many sessions back a place may be: it stays a whole number that every
/// client reads exactly (below 2 to the 53rd).
const PLACE_LEVELS: usize = 4096;

/// The place `at` in the file of the session `back` sessions back, as a
/// client is given it.
pub(super) fn place(back: usize, at: u64) -> Option<u64> {
    (back < PLACE_LEVELS && at < 1 << PLACE_BITS).then(|| ((back as u64) << PLACE_BITS) | at)
}

/// What [`place`] was made of.
pub(super) fn place_parts(place: u64) -> (usize, u64) {
    (
        (place >> PLACE_BITS) as usize,
        place & ((1 << PLACE_BITS) - 1),
    )
}

/// Where a session that continues another one begins. A session that was
/// forked from another, or carried on in a new file, starts with the summary
/// of what came before: its first record is a `compact_boundary` that names
/// the last record before it (`logicalParentUuid`), and a `derived-from` line
/// names the sessions it comes from.
pub(super) struct Start {
    /// The record the summary stands for the conversation up to.
    pub after: String,
    /// The sessions it may be in, the likeliest first.
    pub sessions: Vec<String>,
}

/// Reads [`Start`] off a session file; `None` for a session that begins with
/// its own first message. `own` is the id of the session.
pub(super) fn start(path: &Path, own: &str) -> Option<Start> {
    let mut buffered = BufReader::new(File::open(path).ok()?);
    let mut after = None;
    let mut derived: Option<Vec<u8>> = None;
    loop {
        let mut line = Vec::new();
        if buffered.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if after.is_none() && Lines::Claude.of_the_conversation(&line) {
            let entry = serde_json::from_slice::<Value>(&line).ok()?;
            if entry["subtype"] != "compact_boundary" {
                return None;
            }
            after = Some(entry["logicalParentUuid"].as_str()?.to_owned());
        }
        // The last such line says the most.
        if memchr::memmem::find(&line, b"\"type\":\"derived-from\"").is_some() {
            derived = Some(line);
        }
    }
    let after = after.filter(|after| valid_id(after))?;
    let derived = serde_json::from_slice::<Value>(&derived?).ok()?;
    let mut sessions: Vec<String> = Vec::new();
    for session in derived["sessions"].as_array()?.iter().rev() {
        if let Some(id) = session["id"].as_str() {
            if id != own && valid_id(id) && !sessions.iter().any(|known| known == id) {
                sessions.push(id.to_owned());
            }
        }
    }
    Some(Start { after, sessions })
}

/// Where in a session file the record `uuid` ends, if it is in there.
pub(super) fn end_of_record(path: &Path, uuid: &str) -> Option<u64> {
    let key = format!("\"uuid\":\"{uuid}\"");
    let mut buffered = BufReader::new(File::open(path).ok()?);
    let mut place = 0;
    loop {
        let mut line = Vec::new();
        let count = buffered.read_until(b'\n', &mut line).ok()?;
        if count == 0 {
            return None;
        }
        place += count as u64;
        if memchr::memmem::find(&line, key.as_bytes()).is_some() {
            return Some(place);
        }
    }
}

/// The session the one in `path` continues, and the place in that session's
/// file up to which it is the same conversation: what is before the start of
/// `path`. `file_of` finds a session's file by its id.
pub(super) fn origin(
    path: &Path,
    own: &str,
    file_of: impl Fn(&str) -> Option<PathBuf>,
) -> Option<(String, u64)> {
    let start = start(path, own)?;
    start.sessions.into_iter().find_map(|id| {
        let before = end_of_record(&file_of(&id)?, &start.after)?;
        Some((id, before))
    })
}

/// How much of the start of a session file is looked at for what it repeats
/// of the session it continues.
pub(super) const START_BYTES: u64 = 1_000_000;

/// The ids of the items that `lines`, the first of a session file, make. A
/// session that continues another one repeats the last messages of that one
/// after its summary, under their own ids: a part of the other session's
/// history is given without them.
pub(super) fn ids_of(lines: &[(u64, Vec<u8>)]) -> std::collections::HashSet<String> {
    let mut reader = Reader::default();
    lines
        .iter()
        .flat_map(|(_, line)| reader.items(line))
        .filter(|item| matches!(item["t"].as_str(), Some("user" | "text" | "tool" | "note")))
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect()
}

/// Under this key an item carries the place in the file of the line it came
/// from, while a part of the history is put together. It is not sent.
const PLACE: &str = "@";

/// Characters of one message at most.
const TEXT_LIMIT: usize = 40_000;

pub(super) fn valid_id(id: &str) -> bool {
    (8..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
}

/// The file of a session, by its id or the start of it. Claude Code keeps one
/// folder per project; the newest file with that id wins.
pub(super) fn session_file(home: &Path, id: &str) -> Option<PathBuf> {
    if !valid_id(id) {
        return None;
    }
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut consider = |path: PathBuf| {
        let Ok(modified) = std::fs::metadata(&path).and_then(|meta| meta.modified()) else {
            return;
        };
        if newest.as_ref().is_none_or(|(time, _)| modified > *time) {
            newest = Some((modified, path));
        }
    };
    for dir in sessions::folders(home)
        .iter()
        .filter_map(|folder| std::fs::read_dir(folder.join("projects")).ok())
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
    {
        // A whole id names the file; the start of one needs a look through the folder.
        if id.len() >= 36 {
            let path = dir.join(format!("{id}.jsonl"));
            if path.is_file() {
                consider(path);
            }
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if file_name
                .to_str()
                .is_some_and(|name| name.starts_with(id) && name.ends_with(".jsonl"))
            {
                consider(entry.path());
            }
        }
    }
    newest.map(|(_, path)| path)
}

/// The history of a session file: its last items, the model and effort of the
/// last answer, and the place in the file where following goes on.
pub(super) struct History {
    pub items: Vec<Value>,
    pub meta: Option<Value>,
    pub file: File,
    pub reader: Reader,
    /// The start of a line that was not finished when the history was read.
    pub rest: Vec<u8>,
    /// Where in the session file `items` begin, when there is more before
    /// them: what [`earlier`] is asked with.
    pub earlier: Option<u64>,
}

/// Where the lines of a file that is read are in the session file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Places {
    /// It is the session file.
    Own,
    /// It is a copy of a part of it (see `far`): a line says where it is in
    /// front of itself, as a number and a tab, or its place is not known.
    Marked,
}

/// The place a line of a copy carries in front of itself, and the line.
fn marked(line: &[u8]) -> (Option<u64>, &[u8]) {
    let digits = line.iter().take_while(|byte| byte.is_ascii_digit()).count();
    if digits == 0 || digits > 19 || line.get(digits) != Some(&b'\t') {
        return (None, line);
    }
    let place = std::str::from_utf8(&line[..digits])
        .ok()
        .and_then(|digits| digits.parse().ok());
    (place, &line[digits + 1..])
}

/// A part of the history that lies before what a client has.
pub(super) struct Page {
    pub items: Vec<Value>,
    /// Where in the file these items begin, when there is more before them.
    pub earlier: Option<u64>,
}

/// What the lines of a file are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Lines {
    /// Claude Code's records.
    #[default]
    Claude,
    /// Claude Code's records of an agent that a session started for itself, in that agent's own
    /// file beside the session's (`agent::claude::helpers`). They are the same records, each
    /// marked as being off the session's conversation (`isSidechain`): in this file they are the
    /// conversation.
    Helper,
    /// Items, one in each line, as an agent that reports itself writes them
    /// (see `agent::live`).
    Items,
}

impl Lines {
    /// Whether a line is a record of the conversation; the others are
    /// bookkeeping, and some of them very long.
    fn of_the_conversation(self, line: &[u8]) -> bool {
        self == Self::Items || memchr::memmem::find(line, b"\"uuid\":\"").is_some()
    }
}

/// Opens a file of lines to read. The file of an agent that reports itself is named by that
/// agent's report, and was checked to be the agent's own (`agent::live`, `Report::chat`): it is
/// opened as the file it was then, never through a link that was put in its place since.
fn open(path: &Path, kind: Lines) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if kind == Lines::Items {
        options.custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)
}

/// The lines of the session file that begin at `from` or later and before
/// `before`, each with its place; and the place of the first of them (which
/// is `before` or more when there is none).
pub(super) fn lines_between(
    path: &Path,
    kind: Lines,
    from: u64,
    before: u64,
) -> std::io::Result<(u64, Vec<(u64, Vec<u8>)>)> {
    let mut buffered = BufReader::new(open(path, kind)?);
    let mut place = from;
    if from > 0 {
        // The line that holds the byte before `from` belongs to what is
        // earlier, whether it ends there or goes on.
        buffered.seek(SeekFrom::Start(from - 1))?;
        let mut skipped = Vec::new();
        buffered.read_until(b'\n', &mut skipped)?;
        place = from - 1 + skipped.len() as u64;
    }
    let first = place;
    let mut lines = Vec::new();
    while place < before {
        let mut line = Vec::new();
        let count = buffered.read_until(b'\n', &mut line)?;
        if count == 0 || line.last() != Some(&b'\n') {
            break;
        }
        if kind.of_the_conversation(&line) {
            lines.push((place, line));
        }
        place += count as u64;
    }
    Ok((first, lines))
}

/// The part of a session's history that ends before the place `before`: its
/// last [`EARLIER_ITEMS`] items or a few more, since a line is given whole.
/// `look` answers the lines between two places as [`lines_between`] does (for
/// a session on another machine, that machine is asked).
pub(super) fn earlier<E>(
    before: u64,
    kind: Lines,
    mut look: impl FnMut(u64, u64) -> Result<(u64, Vec<(u64, Vec<u8>)>), E>,
) -> Result<Page, E> {
    let mut before = before;
    for _ in 0..EARLIER_LOOKS {
        if before == 0 {
            break;
        }
        let from = before.saturating_sub(HISTORY_BYTES);
        let (first, lines) = look(from, before)?;
        // No line begins in there (one line is longer than the stretch): the
        // next look ends inside that line and takes it whole.
        let floor = if first >= before { from } else { first };
        let page = page(lines, kind, (floor > 0).then_some(floor));
        if !page.items.is_empty() || page.earlier.is_none() {
            return Ok(page);
        }
        before = floor;
    }
    Ok(Page {
        items: Vec::new(),
        earlier: (before > 0).then_some(before),
    })
}

/// The items of `lines`, read as a part of its own: the last
/// [`EARLIER_ITEMS`], from the start of a line on. `floor` is where the lines
/// were looked for from, when the file has more before that. Every step in
/// there has ended, whether its end is among the lines or not.
fn page(lines: Vec<(u64, Vec<u8>)>, kind: Lines, floor: Option<u64>) -> Page {
    let mut reader = Reader::of(kind);
    let mut items: Vec<Value> = Vec::new();
    for (place, line) in lines {
        for mut item in reader.items(&line) {
            if item["t"] == "rewind" {
                rewind(&mut items, &item);
            } else if item["t"] != "meta" {
                item[PLACE] = json!(place);
                items.push(item);
            }
        }
    }
    let (mut items, earlier) = last_of(items, EARLIER_ITEMS, floor);
    let ended: std::collections::HashSet<String> = items
        .iter()
        .filter(|item| item["t"] == "done")
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    let open: Vec<Value> = items
        .iter()
        .filter(|item| item["t"] == "tool")
        .filter_map(|item| item["id"].as_str())
        .filter(|id| !ended.contains(*id))
        .map(|id| json!({"t": "done", "id": id, "error": false}))
        .collect();
    items.extend(open);
    Page { items, earlier }
}

/// The last `count` of `items`, from the start of a line on, without the ends
/// of steps that began before them and without the places; and the place they
/// begin at when there is more before them (`floor` when all are taken).
fn last_of(mut items: Vec<Value>, count: usize, floor: Option<u64>) -> (Vec<Value>, Option<u64>) {
    let mut start = items.len().saturating_sub(count);
    while start > 0
        && !items[start][PLACE].is_null()
        && items[start - 1][PLACE] == items[start][PLACE]
    {
        start -= 1;
    }
    let earlier = if start > 0 {
        items[start][PLACE].as_u64()
    } else {
        floor
    };
    let mut items = items.split_off(start);
    // A step that began before the part that is sent needs no end of its own.
    let known: std::collections::HashSet<String> = items
        .iter()
        .filter(|item| item["t"] == "tool")
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    items.retain(|item| {
        item["t"] != "done" || item["id"].as_str().is_some_and(|id| known.contains(id))
    });
    for item in &mut items {
        if let Some(fields) = item.as_object_mut() {
            fields.remove(PLACE);
        }
    }
    (items, earlier)
}

pub(super) fn history(path: &Path, kind: Lines, places: Places) -> std::io::Result<History> {
    let mut file = open(path, kind)?;
    let size = file.metadata()?.len();
    let mut buffered = BufReader::new(&mut file);
    let mut place = 0;
    if size > HISTORY_BYTES {
        place = size - HISTORY_BYTES;
        buffered.seek(SeekFrom::Start(place))?;
        let mut skipped = Vec::new();
        buffered.read_until(b'\n', &mut skipped)?; // the rest of a line that began earlier
        place += skipped.len() as u64;
    }
    // Where what is read begins in the session file, as far as that is known.
    let mut floor = (places == Places::Own).then_some(place);
    let mut reader = Reader::of(kind);
    let mut items: Vec<Value> = Vec::new();
    let mut rest = Vec::new();
    loop {
        let mut line = Vec::new();
        let count = buffered.read_until(b'\n', &mut line)?;
        if count == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            rest = line;
            break;
        }
        let (at, record) = match places {
            Places::Own => (Some(place), &line[..]),
            Places::Marked => marked(&line),
        };
        place += count as u64;
        if floor.is_none() {
            floor = at;
        }
        for mut item in reader.items(record) {
            if item["t"] == "rewind" {
                rewind(&mut items, &item);
            } else {
                if let Some(at) = at {
                    item[PLACE] = json!(at);
                }
                items.push(item);
            }
        }
    }
    drop(buffered);
    let meta = items
        .iter()
        .rev()
        .find(|item| item["t"] == "meta")
        .cloned()
        .map(|mut meta| {
            if let Some(fields) = meta.as_object_mut() {
                fields.remove(PLACE);
            }
            meta
        });
    items.retain(|item| item["t"] != "meta");
    let (items, earlier) = last_of(items, HISTORY_ITEMS, floor.filter(|floor| *floor > 0));
    Ok(History {
        items,
        meta,
        file,
        reader,
        rest,
        earlier,
    })
}

/// How much of the end of a session file is searched for its last answer.
const LAST_ANSWER_BYTES: u64 = 2_000_000;

/// Model, effort and tokens of the last answer in a session file (a `meta`
/// item).
pub(super) fn last_answer(path: &Path) -> Option<Value> {
    let size = std::fs::metadata(path).ok()?.len();
    let (_, lines) = lines_between(
        path,
        Lines::Claude,
        size.saturating_sub(LAST_ANSWER_BYTES),
        size,
    )
    .ok()?;
    lines.iter().rev().find_map(|(_, line)| {
        Reader::default()
            .items(line)
            .into_iter()
            .find(|item| item["t"] == "meta")
    })
}

/// How much of the end of a conversation is read for [`latest`].
const LATEST_BYTES: u64 = 1_500_000;

/// Where a conversation stands, for a notification about it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Latest {
    /// What the agent said last in its turn.
    pub said: Option<String>,
    /// The step it has begun and not ended: what it waits with when it asks.
    pub step: Option<String>,
}

/// Reads the end of a conversation's file. Nothing is found in a file that
/// cannot be read.
pub(super) fn latest(path: &Path, kind: Lines) -> Latest {
    let Ok(size) = std::fs::metadata(path).map(|meta| meta.len()) else {
        return Latest::default();
    };
    let Ok((_, lines)) = lines_between(path, kind, size.saturating_sub(LATEST_BYTES), size) else {
        return Latest::default();
    };
    let mut reader = Reader::of(kind);
    let mut said = None;
    let mut begun: Vec<(String, String)> = Vec::new();
    for (_, line) in lines {
        for item in reader.items(&line) {
            let id = item["id"].as_str().unwrap_or_default();
            match item["t"].as_str() {
                // The person's turn, or the conversation went back: what was
                // before is not the latest.
                Some("user" | "rewind") => {
                    said = None;
                    begun.clear();
                }
                Some("text") => said = item["text"].as_str().map(str::to_owned),
                Some("tool") => {
                    let label = ["label", "name"]
                        .iter()
                        .filter_map(|key| item[*key].as_str())
                        .find(|text| !text.is_empty());
                    begun.push((id.to_owned(), label.unwrap_or_default().to_owned()));
                }
                Some("done") => begun.retain(|(step, _)| step != id),
                _ => {}
            }
        }
    }
    Latest {
        said,
        step: begun
            .pop()
            .map(|(_, label)| label)
            .filter(|label| !label.is_empty()),
    }
}

/// Takes out of `items` what a `rewind` item says is gone. The model and
/// effort of the last answer stay known.
fn rewind(items: &mut Vec<Value>, rewind: &Value) {
    let keep = rewind["after"]
        .as_str()
        .and_then(|id| {
            items
                .iter()
                .rposition(|item| item["t"] != "done" && item["t"] != "meta" && item["id"] == id)
        })
        .map_or(0, |place| place + 1);
    let gone = items.split_off(keep);
    items.extend(gone.into_iter().filter(|item| item["t"] == "meta"));
}

/// Turns lines of a session file into items. It remembers the last `meta` it
/// gave, so that one is only given again when it changes, and how the records
/// follow each other, so that it notices when the conversation went back.
#[derive(Default)]
pub(super) struct Reader {
    kind: Lines,
    meta: Option<Value>,
    /// The place in the file of every record read, by its uuid.
    records: HashMap<String, usize>,
    /// The record read last.
    last: Option<String>,
    /// The items given that a client keeps in order: the place of their record,
    /// and their id.
    given: Vec<(usize, String)>,
}

impl Reader {
    pub(super) fn of(kind: Lines) -> Self {
        Self {
            kind,
            ..Self::default()
        }
    }

    /// Whether a record is off the conversation that is read: what an agent of the session's own
    /// did. In that agent's own file ([`Lines::Helper`]) nothing is.
    fn aside(&self, entry: &Value) -> bool {
        self.kind != Lines::Helper && entry["isSidechain"].as_bool() == Some(true)
    }

    pub fn items(&mut self, line: &[u8]) -> Vec<Value> {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return Vec::new();
        };
        if self.kind == Lines::Items {
            let mut item = reported(&entry);
            item.iter_mut().for_each(mark_lead);
            return item.into_iter().collect();
        }
        let mut found = Vec::new();
        found.extend(self.link(&entry));
        let place = self.records.len().saturating_sub(1);
        let mut items = self.read(&entry);
        for item in &mut items {
            if matches!(item["t"].as_str(), Some("user" | "text" | "tool" | "note")) {
                if let Some(id) = item["id"].as_str() {
                    self.given.push((place, id.to_owned()));
                }
            }
            // When it was said, as the file has it.
            if matches!(item["t"].as_str(), Some("user" | "text" | "note")) {
                if let Some(at) = entry["timestamp"].as_str() {
                    item["at"] = json!(at);
                }
            }
            mark_lead(item);
        }
        found.extend(items);
        found
    }

    /// Notes where a record hangs in the conversation. A message of the person
    /// that follows an earlier record than the last one means the conversation
    /// went back to there: the answer is the `rewind` item for it, if items
    /// were given for what is gone. (Results of steps that ran side by side
    /// hang off earlier records too, and take nothing back.)
    fn link(&mut self, entry: &Value) -> Option<Value> {
        if self.aside(entry) {
            return None;
        }
        let uuid = entry["uuid"].as_str()?;
        let mut rewind = None;
        if let Some(parent) = entry["parentUuid"].as_str() {
            if self.last.as_deref() != Some(parent) && starts_a_turn(entry) {
                if let Some(&place) = self.records.get(parent) {
                    let keep = self.given.partition_point(|(at, _)| *at <= place);
                    if keep < self.given.len() {
                        self.given.truncate(keep);
                        rewind = Some(json!({
                            "t": "rewind",
                            "id": uuid,
                            "after": self.given.last().map(|(_, id)| id.clone()),
                        }));
                    }
                }
            }
        }
        let place = self.records.len();
        self.records.insert(uuid.to_owned(), place);
        self.last = Some(uuid.to_owned());
        rewind
    }

    fn read(&mut self, entry: &Value) -> Vec<Value> {
        if self.aside(entry) {
            return Vec::new();
        }
        let kind = entry["type"].as_str().unwrap_or_default();
        if kind == "attachment" {
            return queued(entry);
        }
        // A command that changed nothing (the list of models closed again,
        // "/mcp", "/rename") is written down as the program's own record, and
        // what it printed as another. The rest of those records is not for the
        // conversation.
        if kind == "system" && entry["subtype"] == "local_command" {
            let text = entry["content"].as_str().unwrap_or_default();
            if ![
                "<command-name>",
                "<local-command-stdout>",
                "<local-command-stderr>",
            ]
            .iter()
            .any(|tag| text.trim_start().starts_with(tag))
            {
                return Vec::new();
            }
            return user_text(entry["uuid"].as_str().unwrap_or_default(), text, 0);
        }
        if !matches!(kind, "user" | "assistant") {
            return Vec::new();
        }
        let id = entry["uuid"].as_str().unwrap_or_default();
        let message = &entry["message"];
        if !message.is_object() {
            return Vec::new();
        }
        let content = &message["content"];
        let mut found = Vec::new();
        if kind == "user" {
            if entry["isCompactSummary"].as_bool() == Some(true) {
                return vec![
                    json!({"t": "note", "id": id, "text": "Earlier conversation summarized"}),
                ];
            }
            if entry["isMeta"].as_bool() == Some(true) {
                return Vec::new();
            }
            if let Some(text) = content.as_str() {
                return user_text(id, text, 0);
            }
            let mut texts: Vec<&str> = Vec::new();
            let mut images = 0;
            for block in content.as_array().map(Vec::as_slice).unwrap_or_default() {
                match block["type"].as_str() {
                    Some("text") => texts.push(block["text"].as_str().unwrap_or_default()),
                    Some("image") => images += 1,
                    Some("tool_result") => {
                        let mut done = json!({
                            "t": "done",
                            "id": block["tool_use_id"].as_str().unwrap_or_default(),
                            "error": block["is_error"].as_bool().unwrap_or(false),
                        });
                        // A file that was read as a picture, or a screenshot:
                        // `chat.picture` gives them.
                        let sizes = super::pictures::sizes(&block["content"]);
                        if !sizes.is_empty() {
                            done["images"] = json!(sizes.len());
                            done["sizes"] = json!(sizes);
                        }
                        found.push(done);
                    }
                    _ => {}
                }
            }
            found.extend(sized(user_text(id, &texts.join("\n\n"), images), content));
            return found;
        }
        for (index, block) in content
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            match block["type"].as_str() {
                Some("text") => {
                    let text = block["text"].as_str().unwrap_or_default();
                    if !text.trim().is_empty() {
                        found.push(json!({"t": "text", "id": format!("{id}:{index}"), "text": limited(text, TEXT_LIMIT)}));
                    }
                }
                // What the agent says between two steps can be filed as a summary
                // of its thinking: Claude Code shows it like any message, and
                // marks the record. Without the mark it is the thinking itself
                // (a local model's, say), which is not shown.
                Some("thinking") if entry["thinkingDisplay"] == "updates" => {
                    let text = block["thinking"].as_str().unwrap_or_default();
                    if !text.trim().is_empty() {
                        found.push(json!({"t": "text", "id": format!("{id}:{index}"), "text": limited(text, TEXT_LIMIT)}));
                    }
                }
                Some("tool_use") => {
                    let name = block["name"].as_str().unwrap_or("Tool");
                    let step = block["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{id}:{index}"));
                    let mut step = json!({"t": "tool", "id": step, "name": pretty(name), "label": label(name, &block["input"])});
                    if let Some(file) = file_of(name, &block["input"]) {
                        step["files"] = json!([file]);
                    }
                    found.push(step);
                }
                _ => {}
            }
        }
        let model = message["model"].as_str().unwrap_or_default();
        if !model.is_empty() && !model.starts_with('<') {
            let usage = &message["usage"];
            let tokens: u64 = [
                "input_tokens",
                "cache_read_input_tokens",
                "cache_creation_input_tokens",
            ]
            .iter()
            .map(|key| usage[*key].as_u64().unwrap_or(0))
            .sum();
            let meta = json!({
                "t": "meta",
                "model": model,
                "effort": entry["effort"].as_str().unwrap_or_default(),
                "tokens": tokens,
            });
            if self.meta.as_ref() != Some(&meta) {
                self.meta = Some(meta.clone());
                found.push(meta);
            }
        }
        found
    }
}

/// Marks the words that make a session lead and those that end it (`agent::leads`): a `user`
/// item whose text is exactly the one or the other says so in `lead`, so that a client can show
/// it as what it is. The text stays in the item, for a client that does not know the mark.
pub(super) fn mark_lead(item: &mut Value) {
    if item["t"] != "user" {
        return;
    }
    let lead = match item["text"].as_str() {
        Some(LEAD) => true,
        Some(UNLEAD) => false,
        _ => return,
    };
    item["lead"] = json!(lead);
}

/// Whether a record is the person's doing: a message, or the start of a slash
/// command. Results of steps and what Claude Code adds on its own are not.
fn starts_a_turn(entry: &Value) -> bool {
    if entry["type"] != "user" {
        return false;
    }
    let content = &entry["message"]["content"];
    if let Some(blocks) = content.as_array() {
        if blocks.iter().any(|block| block["type"] == "tool_result") {
            return false;
        }
    }
    if entry["isMeta"].as_bool() == Some(true) {
        let text = content
            .as_str()
            .or_else(|| content[0]["text"].as_str())
            .unwrap_or_default();
        return text.starts_with("<local-command-caveat>");
    }
    true
}

/// A message the person sent while Claude was at work. Claude Code keeps it
/// as an attachment to the step it came in with, not as a message of its own.
fn queued(entry: &Value) -> Vec<Value> {
    let attachment = &entry["attachment"];
    if attachment["type"] != "queued_command"
        || attachment["commandMode"]
            .as_str()
            .is_some_and(|mode| mode != "prompt")
    {
        return Vec::new();
    }
    let id = entry["uuid"].as_str().unwrap_or_default();
    let prompt = &attachment["prompt"];
    if let Some(text) = prompt.as_str() {
        return user_text(id, text, 0);
    }
    let mut texts: Vec<&str> = Vec::new();
    let mut images = 0;
    for block in prompt.as_array().map(Vec::as_slice).unwrap_or_default() {
        match block["type"].as_str() {
            Some("text") => texts.push(block["text"].as_str().unwrap_or_default()),
            Some("image") => images += 1,
            _ => {}
        }
    }
    sized(user_text(id, &texts.join("\n\n"), images), prompt)
}

/// An item that says how many pictures it has says also how large they are.
fn sized(mut items: Vec<Value>, blocks: &Value) -> Vec<Value> {
    for item in items.iter_mut().filter(|item| item["images"].is_u64()) {
        item["sizes"] = json!(super::pictures::sizes(blocks));
    }
    items
}

/// What the person typed, without what Claude Code wraps around it.
fn user_text(id: &str, text: &str, images: u64) -> Vec<Value> {
    let text = without_reminders(text);
    let text = text.trim();
    if text.is_empty() && images == 0 {
        return Vec::new();
    }
    if text.starts_with("<local-command-caveat") || text.starts_with("<user-prompt-submit-hook") {
        return Vec::new();
    }
    if let Some(command) = tag(text, "command-name") {
        let args = tag(text, "command-args").unwrap_or_default();
        return vec![json!({"t": "user", "id": id, "text": format!("{command} {args}").trim()})];
    }
    for name in [
        "local-command-stdout",
        "local-command-stderr",
        "bash-stdout",
        "bash-stderr",
    ] {
        if let Some(answer) = tag(text, name) {
            let answer = without_escapes(&answer);
            let answer = answer.trim();
            // "Compacted" comes with the summary, which has a note of its own.
            if answer.is_empty() || answer.starts_with("Compacted") {
                return Vec::new();
            }
            return vec![json!({"t": "note", "id": id, "text": limited(answer, 4000)})];
        }
    }
    if let Some(shell) = tag(text, "bash-input") {
        return vec![json!({"t": "user", "id": id, "text": format!("! {shell}")})];
    }
    if text.starts_with("<task-notification") {
        let summary =
            tag(text, "summary").unwrap_or_else(|| "A background task reported back.".to_owned());
        return vec![json!({"t": "note", "id": id, "text": summary})];
    }
    if starts_with_tag(text) {
        return Vec::new();
    }
    if text.starts_with("[Request interrupted") {
        return vec![json!({"t": "note", "id": id, "text": "Interrupted"})];
    }
    let mut item = json!({"t": "user", "id": id, "text": limited(text, TEXT_LIMIT)});
    if images > 0 {
        item["images"] = json!(images);
    }
    vec![item]
}

/// The text between `<name>` and `</name>`.
fn tag(text: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let close = format!("</{name}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim().to_owned())
}

/// `<word>` or `<two-words>` at the start: something Claude Code put there.
fn starts_with_tag(text: &str) -> bool {
    let Some(rest) = text.strip_prefix('<') else {
        return false;
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_lowercase() || *c == '-')
        .collect();
    !name.is_empty() && rest[name.len()..].starts_with('>')
}

pub(super) fn without_reminders(text: &str) -> String {
    let (open, close) = ("<system-reminder>", "</system-reminder>");
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(open) {
        let Some(end) = rest[start..].find(close) else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = rest[start + end + close.len()..].trim_start();
    }
    out.push_str(rest);
    out
}

/// Without the colour codes a command's answer carries.
pub(super) fn without_escapes(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// An item that an agent wrote itself: the fields a client knows, and nothing
/// when one is missing.
fn reported(entry: &Value) -> Option<Value> {
    let id = entry["id"].as_str().filter(|id| !id.is_empty())?;
    let kind = entry["t"].as_str()?;
    let text = || {
        entry["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(|text| limited(text, TEXT_LIMIT))
    };
    let mut item = json!({ "t": kind, "id": limited(id, 200) });
    match kind {
        "user" => {
            let images = entry["images"].as_u64().unwrap_or_default();
            let text = text();
            if text.is_none() && images == 0 {
                return None;
            }
            item["text"] = json!(text.unwrap_or_default());
            if images > 0 {
                item["images"] = json!(images);
            }
        }
        "text" | "note" => item["text"] = json!(text()?),
        "tool" => {
            item["name"] = json!(short(entry["name"].as_str()?));
            item["label"] = json!(short(entry["label"].as_str().unwrap_or_default()));
        }
        "done" => item["error"] = json!(entry["error"].as_bool().unwrap_or_default()),
        "rewind" => {
            item["after"] = match &entry["after"] {
                Value::String(after) => json!(after),
                _ => Value::Null,
            }
        }
        _ => return None,
    }
    if matches!(kind, "user" | "text" | "note")
        && let Some(at) = entry["at"].as_str()
    {
        item["at"] = json!(limited(at, 40));
    }
    Some(item)
}

fn limited(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => text[..end].to_owned(),
        None => text.to_owned(),
    }
}

/// One line, 140 characters at most.
fn short(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(139) {
        Some((end, _)) => format!("{}\u{2026}", &text[..end]),
        None => text,
    }
}

/// `mcp__server__Some_Tool` reads "Some Tool".
pub(super) fn pretty(tool: &str) -> String {
    let tool = if tool.starts_with("mcp__") {
        tool.rsplit("__").next().unwrap_or(tool)
    } else {
        tool
    };
    tool.replace('_', " ")
}

/// The file that a step reads or changes: several are told apart by it, as many have one name.
fn file_of<'a>(name: &str, input: &'a Value) -> Option<&'a str> {
    let path = input["file_path"].as_str();
    let path = path.or(input["notebook_path"].as_str())?;
    let has_one = matches!(
        name,
        "Read" | "Edit" | "MultiEdit" | "Write" | "NotebookEdit"
    );
    (has_one && !path.trim().is_empty()).then_some(path)
}

/// A step by what it does: the command's description, the file's name, the query.
pub(super) fn label(name: &str, input: &Value) -> String {
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    if name == "Bash" {
        return short(text("description").or(text("command")).unwrap_or("Command"));
    }
    // A question to the person is the step.
    if let Some(question) = input["questions"][0]["question"].as_str() {
        if !question.trim().is_empty() {
            return short(question);
        }
    }
    if matches!(name, "Read" | "Edit" | "Write" | "NotebookEdit") {
        if let Some(path) = text("file_path").or(text("notebook_path")) {
            let file = Path::new(path)
                .file_name()
                .and_then(|file| file.to_str())
                .unwrap_or(path);
            return format!("{name} {file}");
        }
    }
    for key in [
        "description",
        "query",
        "pattern",
        "skill",
        "url",
        "prompt",
        "subject",
        "title",
    ] {
        if let Some(value) = text(key) {
            return short(&format!("{}: {value}", pretty(name)));
        }
    }
    pretty(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(reader: &mut Reader, entry: Value) -> Vec<Value> {
        reader.items(entry.to_string().as_bytes())
    }

    #[test]
    fn what_is_said_between_steps_is_told_and_thinking_is_not() {
        let entry = |id: &str, display: Value, thinking: &str| {
            json!({"type": "assistant", "uuid": id, "thinkingDisplay": display, "message": {
                "content": [{"type": "thinking", "thinking": thinking, "signature": "s"}]}})
        };
        let mut reader = Reader::default();
        assert_eq!(
            items(
                &mut reader,
                entry("a1", json!("updates"), "Both screens render correctly.")
            ),
            vec![json!({"t": "text", "id": "a1:0", "text": "Both screens render correctly."})]
        );
        assert!(items(&mut reader, entry("a2", json!("updates"), "")).is_empty());
        assert!(items(&mut reader, entry("a3", Value::Null, "The user wants")).is_empty());
        assert!(items(&mut reader, entry("a4", json!("full"), "The user wants")).is_empty());
    }

    #[test]
    fn a_command_that_changed_nothing_is_told_too() {
        let mut reader = Reader::default();
        let said = |uuid: &str, subtype: &str, content: &str| json!({"type": "system", "subtype": subtype, "uuid": uuid, "content": content, "isMeta": false});
        assert_eq!(
            items(
                &mut reader,
                said(
                    "s1",
                    "local_command",
                    "<command-name>/model</command-name>\n <command-message>model</command-message>\n <command-args></command-args>"
                )
            ),
            vec![json!({"t": "user", "id": "s1", "text": "/model"})]
        );
        assert_eq!(
            items(
                &mut reader,
                said(
                    "s2",
                    "local_command",
                    "<local-command-stdout>Kept model as `Opus 5.5`</local-command-stdout>"
                )
            ),
            vec![json!({"t": "note", "id": "s2", "text": "Kept model as `Opus 5.5`"})]
        );
        assert!(items(&mut reader, said("s3", "local_command", "anything else")).is_empty());
        assert!(
            items(
                &mut reader,
                said("s4", "turn_duration", "<command-name>/x</command-name>")
            )
            .is_empty()
        );
    }

    #[test]
    fn an_answer_gives_text_steps_and_meta_once() {
        let mut reader = Reader::default();
        let entry = json!({"type": "assistant", "uuid": "a1", "effort": "high", "message": {
        "model": "claude-opus-5-5", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90},
        "content": [
            {"type": "thinking", "thinking": "hm"},
            {"type": "text", "text": "Hello **there**"},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls -la", "description": "List files"}},
            {"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/a/b/notes.md"}},
            {"type": "tool_use", "id": "t3", "name": "mcp__work__Gmail_Search", "input": {"query": "from:x"}},
        ]}});
        let found = items(&mut reader, entry.clone());
        assert_eq!(
            found[0],
            json!({"t": "text", "id": "a1:1", "text": "Hello **there**"})
        );
        assert_eq!(found[1]["label"], "List files");
        assert_eq!(found[2]["label"], "Read notes.md");
        assert_eq!(found[2]["files"], json!(["/a/b/notes.md"]));
        assert_eq!(found[3]["label"], "Gmail Search: from:x");
        assert!(found[1]["files"].is_null() && found[3]["files"].is_null());
        assert_eq!(
            found[4],
            json!({"t": "meta", "model": "claude-opus-5-5", "effort": "high", "tokens": 100})
        );
        assert_eq!(
            items(&mut reader, entry).len(),
            4,
            "the same meta is not given twice"
        );
    }

    #[test]
    fn what_the_person_sent() {
        let mut reader = Reader::default();
        let user =
            |content: Value| json!({"type": "user", "uuid": "u1", "message": {"content": content}});
        assert_eq!(
            items(
                &mut reader,
                user(json!("hi <system-reminder>secret</system-reminder> there"))
            ),
            vec![json!({"t": "user", "id": "u1", "text": "hi there"})]
        );
        assert_eq!(
            items(
                &mut reader,
                user(json!(
                    "<command-name>/model</command-name><command-args>opus</command-args>"
                ))
            ),
            vec![json!({"t": "user", "id": "u1", "text": "/model opus"})]
        );
        assert_eq!(
            items(
                &mut reader,
                user(json!(
                    "<local-command-stdout>Set model to \u{1b}[1mOpus 5.5\u{1b}[22m</local-command-stdout>"
                ))
            ),
            vec![json!({"t": "note", "id": "u1", "text": "Set model to Opus 5.5"})]
        );
        assert!(
            items(
                &mut reader,
                user(json!("<local-command-caveat>x</local-command-caveat>"))
            )
            .is_empty()
        );
        assert!(items(&mut reader, user(json!("<some-tag>x</some-tag>"))).is_empty());
        let mixed = user(json!([
            {"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": []},
            {"type": "image", "source": {}},
            {"type": "text", "text": "look at this"},
        ]));
        assert_eq!(
            items(&mut reader, mixed),
            vec![
                json!({"t": "done", "id": "t1", "error": true}),
                json!({"t": "user", "id": "u1", "text": "look at this", "images": 1, "sizes": [null]}),
            ]
        );
        let mut side = user(json!("from a helper agent"));
        side["isSidechain"] = json!(true);
        assert!(items(&mut reader, side).is_empty());
        let sent_meanwhile = |prompt: Value, mode: &str| {
            json!({"type": "attachment", "uuid": "q1", "attachment": {
                "type": "queued_command", "prompt": prompt, "commandMode": mode}})
        };
        assert_eq!(
            items(&mut reader, sent_meanwhile(json!("also this"), "prompt")),
            vec![json!({"t": "user", "id": "q1", "text": "also this"})]
        );
        assert_eq!(
            items(
                &mut reader,
                sent_meanwhile(
                    json!([{"type": "image"}, {"type": "text", "text": "and this"}]),
                    "prompt"
                )
            ),
            vec![
                json!({"t": "user", "id": "q1", "text": "and this", "images": 1, "sizes": [null]})
            ]
        );
        assert!(items(&mut reader, sent_meanwhile(json!("ls"), "bash")).is_empty());
        assert!(
            items(
                &mut reader,
                json!({"type": "attachment", "uuid": "a1", "attachment": {"type": "todo_reminder"}})
            )
            .is_empty()
        );
    }

    #[test]
    fn a_restored_conversation_takes_back_what_came_after() {
        let mut reader = Reader::default();
        let user = |uuid: &str, parent: &str, text: &str| json!({"type": "user", "uuid": uuid, "parentUuid": parent, "message": {"content": text}});
        let answer = |uuid: &str, parent: &str, content: Value| json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "message": {"content": content}});
        let result = |uuid: &str, parent: &str, step: &str| json!({"type": "user", "uuid": uuid, "parentUuid": parent, "message": {"content": [{"type": "tool_result", "tool_use_id": step}]}});
        let mut all: Vec<Value> = Vec::new();
        fn take(all: &mut Vec<Value>, reader: &mut Reader, entry: Value) -> Vec<Value> {
            let found = items(reader, entry);
            for item in &found {
                if item["t"] == "rewind" {
                    rewind(all, item);
                } else {
                    all.push(item.clone());
                }
            }
            found
        }
        take(&mut all, &mut reader, user("u1", "root", "first"));
        take(
            &mut all,
            &mut reader,
            answer("a1", "u1", json!([{"type": "text", "text": "one"}])),
        );
        // A record without items of its own, as a slash command's output is.
        take(
            &mut all,
            &mut reader,
            json!({"type": "system", "uuid": "s1", "parentUuid": "a1", "subtype": "turn_duration"}),
        );
        take(&mut all, &mut reader, user("u2", "s1", "look at this"));
        // Two steps side by side: the second result hangs off an earlier record, which is no going back.
        take(
            &mut all,
            &mut reader,
            answer(
                "a2",
                "u2",
                json!([{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]),
            ),
        );
        take(
            &mut all,
            &mut reader,
            answer(
                "a3",
                "a2",
                json!([{"type": "tool_use", "id": "t2", "name": "Read", "input": {}}]),
            ),
        );
        take(&mut all, &mut reader, result("r1", "a2", "t1"));
        let side = take(&mut all, &mut reader, result("r2", "a3", "t2"));
        assert!(side.iter().all(|item| item["t"] != "rewind"));
        take(
            &mut all,
            &mut reader,
            answer("a4", "r2", json!([{"type": "text", "text": "a picture"}])),
        );
        assert_eq!(all.iter().filter(|item| item["t"] != "done").count(), 6);

        // Restored to the end of the first answer, and a new message from there.
        let back = take(&mut all, &mut reader, user("u3", "s1", "status?"));
        assert_eq!(back[0], json!({"t": "rewind", "id": "u3", "after": "a1:0"}));
        let left: Vec<&str> = all.iter().filter_map(|item| item["id"].as_str()).collect();
        assert_eq!(left, ["u1", "a1:0", "u3"]);

        // The conversation goes on from there without another rewind.
        let on = take(
            &mut all,
            &mut reader,
            answer("a5", "u3", json!([{"type": "text", "text": "fine"}])),
        );
        assert!(on.iter().all(|item| item["t"] != "rewind"));

        // Back to before the very first message: nothing is left to keep.
        let mut reader = Reader::default();
        items(
            &mut reader,
            json!({"type": "system", "uuid": "s0", "parentUuid": null, "subtype": "x"}),
        );
        items(&mut reader, user("u1", "s0", "first"));
        let back = items(&mut reader, user("u2", "s0", "first, again"));
        assert_eq!(back[0], json!({"t": "rewind", "id": "u2", "after": null}));
    }

    #[test]
    fn history_keeps_the_end_and_the_unfinished_line() {
        let dir = std::env::temp_dir().join(format!("varp-transcript-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let mut text = String::new();
        for index in 0..200 {
            text += &json!({"type": "user", "uuid": format!("u{index}"), "message": {"content": format!("message {index}")}}).to_string();
            text.push('\n');
        }
        text += "{\"type\":\"user\",\"uuid\":\"half";
        std::fs::write(&path, &text).unwrap();
        let history = history(&path, Lines::Claude, Places::Own).unwrap();
        assert_eq!(history.items.len(), HISTORY_ITEMS);
        assert_eq!(history.items.last().unwrap()["text"], "message 199");
        assert_eq!(history.rest, b"{\"type\":\"user\",\"uuid\":\"half");

        // What is before can be asked for, a page at a time, up to the start.
        let first_sent = text.match_indices('\n').nth(39).unwrap().0 as u64 + 1;
        assert_eq!(history.earlier, Some(first_sent));
        let look = |from, before| lines_between(&path, Lines::Claude, from, before);
        let page = earlier(first_sent, Lines::Claude, look).unwrap();
        assert_eq!(page.items.len(), 40);
        assert_eq!(page.items[0]["text"], "message 0");
        assert_eq!(page.items[39]["text"], "message 39");
        assert_eq!(page.earlier, None);
        assert!(page.items[0].get(PLACE).is_none());
        // From a place inside a line: that line belongs to what is before.
        let (first, lines) = lines_between(&path, Lines::Claude, 5, first_sent).unwrap();
        assert_eq!(first, text.find('\n').unwrap() as u64 + 1);
        assert_eq!(lines.len(), 39);
        assert_eq!(
            lines_between(&path, Lines::Claude, first, first + 1)
                .unwrap()
                .1
                .len(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The words that make a session lead, and those that end it, are marked in the items: a
    /// client shows them as what they are. Everything else is as it was.
    #[test]
    fn the_words_for_a_lead_are_marked() {
        let user = |id: &str, text: &str| json!({"type": "user", "uuid": id, "message": {"content": text}});
        let mut reader = Reader::default();
        assert_eq!(
            items(&mut reader, user("u1", LEAD)),
            vec![json!({"t": "user", "id": "u1", "text": LEAD, "lead": true})]
        );
        assert_eq!(
            items(&mut reader, user("u2", &format!("  {UNLEAD}\n"))),
            vec![json!({"t": "user", "id": "u2", "text": UNLEAD, "lead": false})]
        );
        // Only the words themselves: not a message that has them in it, and not the agent's.
        let more = format!("{UNLEAD} And tidy up.");
        assert_eq!(
            items(&mut reader, user("u3", &more)),
            vec![json!({"t": "user", "id": "u3", "text": more})]
        );
        let echoed = json!({"type": "assistant", "uuid": "a1", "message": {
            "content": [{"type": "text", "text": LEAD}]}});
        assert_eq!(
            items(&mut reader, echoed),
            vec![json!({"t": "text", "id": "a1:0", "text": LEAD})]
        );
        // An agent that writes its conversation itself: the same.
        let mut own = Reader::of(Lines::Items);
        assert_eq!(
            items(&mut own, json!({"t": "user", "id": "u1", "text": LEAD})),
            vec![json!({"t": "user", "id": "u1", "text": LEAD, "lead": true})]
        );
        assert_eq!(
            items(
                &mut own,
                json!({"t": "user", "id": "u2", "text": "status?"})
            ),
            vec![json!({"t": "user", "id": "u2", "text": "status?"})]
        );
        assert_eq!(
            items(&mut own, json!({"t": "note", "id": "n1", "text": UNLEAD})),
            vec![json!({"t": "note", "id": "n1", "text": UNLEAD})]
        );
    }

    /// The file of an agent that a session started holds the same records, each marked as off
    /// the session's conversation: read as that agent's file, they are its conversation.
    #[test]
    fn the_records_of_an_agent_of_the_sessions_own() {
        let asked = json!({"type": "user", "uuid": "u1", "isSidechain": true, "agentId": "a1",
            "message": {"content": "Count the trees"}});
        let answered = json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1",
        "isSidechain": true, "agentId": "a1", "message": {"content": [
            {"type": "text", "text": "Four of them."},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}},
        ]}});
        let mut session = Reader::of(Lines::Claude);
        assert!(items(&mut session, asked.clone()).is_empty());
        assert!(items(&mut session, answered.clone()).is_empty());
        let mut own = Reader::of(Lines::Helper);
        assert_eq!(
            items(&mut own, asked),
            vec![json!({"t": "user", "id": "u1", "text": "Count the trees"})]
        );
        assert_eq!(
            items(&mut own, answered),
            vec![
                json!({"t": "text", "id": "a1:0", "text": "Four of them."}),
                json!({"t": "tool", "id": "t1", "name": "Bash", "label": "ls"}),
            ]
        );
    }

    /// A page is cut at the start of a line; a step whose end is not in it
    /// has ended all the same, and an end without its step is left out.
    #[test]
    fn items_an_agent_wrote_itself() {
        let path = std::env::temp_dir().join(format!("varp-items-{}", std::process::id()));
        let mut text = String::new();
        for number in 0..200 {
            let user = json!({"t": "user", "id": format!("u{number}"), "text": "Go on", "x": 1});
            let step =
                json!({"t": "tool", "id": format!("s{number}"), "name": "Shell", "label": "ls"});
            let done = json!({"t": "done", "id": format!("s{number}")});
            text += &format!("{user}\n{step}\n{done}\n");
        }
        text += "{\"t\":\"text\",\"id\":\"a\"}\nnot an item\n{\"t\":\"menu\",\"id\":\"b\"}\n";
        text += &format!("{}\n", json!({"t": "text", "id": "c", "text": "Gone"}));
        text += &format!("{}\n", json!({"t": "rewind", "id": "r", "after": "s199"}));
        text += &format!(
            "{}\n",
            json!({"t": "text", "id": "d", "text": "Hi", "at": "2026-12-17"})
        );
        text += "{\"t\":\"text\"";
        std::fs::write(&path, &text).unwrap();
        let history = history(&path, Lines::Items, Places::Own).unwrap();
        assert_eq!(
            history.items.last().unwrap(),
            &json!({"t": "text", "id": "d", "text": "Hi", "at": "2026-12-17"})
        );
        assert!(!history.items.iter().any(|item| item["id"] == "c"));
        assert_eq!(history.rest, b"{\"t\":\"text\"");
        let mut ids = Vec::new();
        let mut place = history.earlier;
        while let Some(before) = place {
            let look = |from, before| lines_between(&path, Lines::Items, from, before);
            let page = earlier(before, Lines::Items, look).unwrap();
            let own = page.items.iter().filter(|item| item["t"] == "user");
            ids.splice(0..0, own.map(|item| item["id"].clone()).collect::<Vec<_>>());
            place = page.earlier;
        }
        ids.extend(
            history
                .items
                .iter()
                .filter(|i| i["t"] == "user")
                .map(|i| i["id"].clone()),
        );
        let all: Vec<Value> = (0..200).map(|number| json!(format!("u{number}"))).collect();
        assert_eq!(ids, all);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_earlier_page_is_whole() {
        let mut lines: Vec<(u64, Vec<u8>)> = Vec::new();
        let mut add = |entry: Value| {
            let place = lines.len() as u64 * 1000 + 500;
            lines.push((place, format!("{entry}\n").into_bytes()));
        };
        add(
            json!({"type": "user", "uuid": "r0", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "before", "content": "ok"}]}}),
        );
        for index in 0..(EARLIER_ITEMS + 10) {
            add(
                json!({"type": "user", "uuid": format!("u{index}"), "timestamp": "2026-12-11T05:10:00.000Z",
                "message": {"content": format!("message {index}")}}),
            );
        }
        add(
            json!({"type": "assistant", "uuid": "a1", "message": {"id": "m1", "content": [
            {"type": "text", "text": "one"},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}}),
        );
        let all = page(lines.clone(), Lines::Claude, Some(500));
        // The last line gave two items: the page begins with a whole line.
        assert_eq!(all.items[0]["text"], "message 12");
        assert_eq!(all.items[0]["at"], "2026-12-11T05:10:00.000Z");
        assert_eq!(all.earlier, Some(13 * 1000 + 500));
        let last = &all.items[all.items.len() - 1];
        assert_eq!(*last, json!({"t": "done", "id": "t1", "error": false}));
        // Few lines: all of them, and what is before them is at the floor.
        let few = page(lines[..3].to_vec(), Lines::Claude, Some(500));
        assert_eq!(few.items.len(), 2);
        assert_eq!(few.earlier, Some(500));
        assert_eq!(page(lines[..3].to_vec(), Lines::Claude, None).earlier, None);
    }

    /// Megabytes without a line of the conversation are passed over in one
    /// call, and a look that finds nothing still says where to go on.
    #[test]
    fn an_earlier_page_looks_past_what_is_not_conversation() {
        let record = format!(
            "{}\n",
            json!({"type": "user", "uuid": "u1", "message": {"content": "far back"}})
        );
        let mut asked = Vec::new();
        let found = earlier(40_000_000, Lines::Claude, |from, before| {
            asked.push((from, before));
            let lines = if from == 0 {
                vec![(0, record.clone().into_bytes())]
            } else {
                Vec::new()
            };
            Ok::<_, ()>((if from == 0 { 0 } else { from + 7 }, lines))
        })
        .unwrap();
        assert_eq!(found.items.len(), 1);
        assert_eq!(found.earlier, None);
        assert_eq!(asked.len(), 7);
        assert_eq!(asked[1].1, asked[0].0 + 7);
        let none = earlier(HISTORY_BYTES * 40, Lines::Claude, |from, _| {
            Ok::<_, ()>((from, Vec::new()))
        })
        .unwrap();
        assert!(none.items.is_empty());
        assert_eq!(
            none.earlier,
            Some(HISTORY_BYTES * (40 - EARLIER_LOOKS as u64))
        );
    }

    #[test]
    fn a_place_says_how_many_sessions_back() {
        assert_eq!(place(0, 5_826_022), Some(5_826_022));
        assert_eq!(place_parts(5_826_022), (0, 5_826_022));
        let far_back = place(3, 77).unwrap();
        assert_eq!(place_parts(far_back), (3, 77));
        assert!(far_back < 1 << 53);
        assert!(place(PLACE_LEVELS - 1, (1 << PLACE_BITS) - 1).unwrap() < 1 << 53);
        assert_eq!(place(PLACE_LEVELS, 0), None);
        assert_eq!(place(0, 1 << PLACE_BITS), None);
    }

    /// A forked session starts with the summary; the page before it comes
    /// from the session it was forked from, up to the record the summary
    /// names.
    #[test]
    fn a_forked_session_goes_on_in_the_one_it_came_from() {
        let dir = std::env::temp_dir().join(format!("varp-origin-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (source, other, fork) = (
            "11111111-aaaa-4aaa-8aaa-111111111111",
            "22222222-bbbb-4bbb-8bbb-222222222222",
            "33333333-cccc-4ccc-8ccc-333333333333",
        );
        let last = "44444444-dddd-4ddd-8ddd-444444444444";
        let lines = |lines: &[Value]| {
            lines
                .iter()
                .map(|line| line.to_string() + "\n")
                .collect::<String>()
        };
        let before = lines(&[
            json!({"type": "custom-title", "sessionId": source}),
            json!({"type": "user", "uuid": "u1", "message": {"content": "the first question"}}),
            json!({"type": "assistant", "uuid": last, "message": {"id": "m1", "content": [
                {"type": "text", "text": "the first answer"}]}}),
        ]);
        let after = lines(&[
            json!({"type": "system", "uuid": "b1", "subtype": "compact_boundary", "logicalParentUuid": last}),
            json!({"type": "user", "uuid": "u2", "message": {"content": "asked after the summary"}}),
        ]);
        std::fs::write(dir.join(format!("{source}.jsonl")), before.clone() + &after).unwrap();
        std::fs::write(dir.join(format!("{other}.jsonl")), lines(&[
            json!({"type": "user", "uuid": "x1", "message": {"content": "another conversation"}}),
        ])).unwrap();
        let fork_path = dir.join(format!("{fork}.jsonl"));
        std::fs::write(&fork_path, lines(&[
            json!({"type": "derived-from", "sessionId": fork, "sessions": [
                {"type": "claude_code_session", "id": source, "via": "fork"}]}),
            json!({"type": "system", "uuid": "b1", "parentUuid": null, "subtype": "compact_boundary",
                "logicalParentUuid": last}),
            json!({"type": "user", "uuid": "s1", "isCompactSummary": true, "message": {"content": "summary"}}),
            json!({"type": "user", "uuid": "u3", "message": {"content": "asked in the fork"}}),
            // Written later, it says more: itself, and a session without that record.
            json!({"type": "derived-from", "sessionId": fork, "sessions": [
                {"type": "claude_code_session", "id": source, "via": "fork"},
                {"type": "claude_code_session", "id": other, "via": "resume"},
                {"type": "claude_code_session", "id": fork, "via": "compact"}]}),
        ])).unwrap();
        let file_of = |id: &str| Some(dir.join(format!("{id}.jsonl")));

        let found = start(&fork_path, fork).unwrap();
        assert_eq!(found.after, last);
        assert_eq!(found.sessions, vec![other.to_owned(), source.to_owned()]);
        let (id, place) = origin(&fork_path, fork, file_of).unwrap();
        assert_eq!((id.as_str(), place), (source, before.len() as u64));
        // The page before the start of the fork: the source up to that record.
        let page = earlier(place, Lines::Claude, |from, before| {
            lines_between(
                &dir.join(format!("{source}.jsonl")),
                Lines::Claude,
                from,
                before,
            )
        })
        .unwrap();
        let texts: Vec<&str> = page
            .items
            .iter()
            .filter_map(|item| item["text"].as_str())
            .collect();
        assert_eq!(texts, vec!["the first question", "the first answer"]);
        assert_eq!(page.earlier, None);
        // What the fork repeats of it after its summary is known by its id.
        let (_, first) = lines_between(&fork_path, Lines::Claude, 0, START_BYTES).unwrap();
        let repeated = ids_of(&first);
        assert!(repeated.contains("s1") && repeated.contains("u3") && !repeated.contains("b1"));
        // The source begins with its own first message: nothing is before it.
        assert!(origin(&dir.join(format!("{source}.jsonl")), source, file_of).is_none());
        // A fork whose source is gone ends where it begins.
        assert!(origin(&fork_path, fork, |_| None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copy_says_where_its_lines_are() {
        assert_eq!(
            marked(b"1234\t{\"a\":1}\n"),
            (Some(1234), &b"{\"a\":1}\n"[..])
        );
        assert_eq!(marked(b"{\"a\":1}\n"), (None, &b"{\"a\":1}\n"[..]));
        assert_eq!(marked(b"12{\n"), (None, &b"12{\n"[..]));
    }

    #[test]
    fn a_session_file_is_found_by_its_id() {
        let home = std::env::temp_dir().join(format!("varp-home-test-{}", std::process::id()));
        let project = home.join(".claude/projects/-some-project");
        std::fs::create_dir_all(&project).unwrap();
        let id = "0a1b2c3d-1111-2222-3333-444455556666";
        std::fs::write(project.join(format!("{id}.jsonl")), "").unwrap();
        let expected = Some(project.join(format!("{id}.jsonl")));
        assert_eq!(session_file(&home, id), expected);
        assert_eq!(session_file(&home, "0a1b2c3d-1"), expected);
        assert_eq!(session_file(&home, "99999999"), None);
        assert_eq!(session_file(&home, "../../x"), None);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
