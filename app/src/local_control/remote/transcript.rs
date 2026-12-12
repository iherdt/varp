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
//! {"t":"user","id":..,"text":..,"images":n}   what the person sent
//! {"t":"text","id":..,"text":..}              the agent's words (Markdown)
//! {"t":"tool","id":..,"name":..,"label":..}   a step the agent takes
//! {"t":"done","id":..,"error":bool}           that step has ended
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

/// How far back from the end of the file the history is read.
const HISTORY_BYTES: u64 = 6_000_000;

/// Items of that history a client is sent.
const HISTORY_ITEMS: usize = 160;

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
    let projects = std::fs::read_dir(home.join(".claude").join("projects")).ok()?;
    for dir in projects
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
}

pub(super) fn history(path: &Path) -> std::io::Result<History> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let mut buffered = BufReader::new(&mut file);
    if size > HISTORY_BYTES {
        buffered.seek(SeekFrom::Start(size - HISTORY_BYTES))?;
        let mut skipped = Vec::new();
        buffered.read_until(b'\n', &mut skipped)?; // the rest of a line that began earlier
    }
    let mut reader = Reader::default();
    let mut items: Vec<Value> = Vec::new();
    let mut rest = Vec::new();
    loop {
        let mut line = Vec::new();
        if buffered.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            rest = line;
            break;
        }
        for item in reader.items(&line) {
            if item["t"] == "rewind" {
                rewind(&mut items, &item);
            } else {
                items.push(item);
            }
        }
    }
    drop(buffered);
    let meta = items.iter().rev().find(|item| item["t"] == "meta").cloned();
    items.retain(|item| item["t"] != "meta");
    let start = items.len().saturating_sub(HISTORY_ITEMS);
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
    Ok(History {
        items,
        meta,
        file,
        reader,
        rest,
    })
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
    pub fn items(&mut self, line: &[u8]) -> Vec<Value> {
        let Ok(entry) = serde_json::from_slice::<Value>(line) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        found.extend(self.link(&entry));
        let place = self.records.len().saturating_sub(1);
        let items = self.read(&entry);
        for item in &items {
            if matches!(item["t"].as_str(), Some("user" | "text" | "tool" | "note")) {
                if let Some(id) = item["id"].as_str() {
                    self.given.push((place, id.to_owned()));
                }
            }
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
        if entry["isSidechain"].as_bool() == Some(true) {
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
        let kind = entry["type"].as_str().unwrap_or_default();
        if !matches!(kind, "user" | "assistant") || entry["isSidechain"].as_bool() == Some(true) {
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
                    Some("tool_result") => found.push(json!({
                        "t": "done",
                        "id": block["tool_use_id"].as_str().unwrap_or_default(),
                        "error": block["is_error"].as_bool().unwrap_or(false),
                    })),
                    _ => {}
                }
            }
            found.extend(user_text(id, &texts.join("\n\n"), images));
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
                Some("tool_use") => {
                    let name = block["name"].as_str().unwrap_or("Tool");
                    let step = block["id"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{id}:{index}"));
                    found.push(json!({"t": "tool", "id": step, "name": pretty(name), "label": label(name, &block["input"])}));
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

fn without_reminders(text: &str) -> String {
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
fn without_escapes(text: &str) -> String {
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
fn pretty(tool: &str) -> String {
    let tool = if tool.starts_with("mcp__") {
        tool.rsplit("__").next().unwrap_or(tool)
    } else {
        tool
    };
    tool.replace('_', " ")
}

/// A step by what it does: the command's description, the file's name, the query.
fn label(name: &str, input: &Value) -> String {
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    if name == "Bash" {
        return short(text("description").or(text("command")).unwrap_or("Command"));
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
        assert_eq!(found[3]["label"], "Gmail Search: from:x");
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
                json!({"t": "user", "id": "u1", "text": "look at this", "images": 1}),
            ]
        );
        let mut side = user(json!("from a helper agent"));
        side["isSidechain"] = json!(true);
        assert!(items(&mut reader, side).is_empty());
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
        let history = history(&path).unwrap();
        assert_eq!(history.items.len(), HISTORY_ITEMS);
        assert_eq!(history.items.last().unwrap()["text"], "message 199");
        assert_eq!(history.rest, b"{\"type\":\"user\",\"uuid\":\"half");
        std::fs::remove_dir_all(&dir).unwrap();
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
