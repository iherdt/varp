//! What the agents of a Claude Code session do, one by one, for a client that shows them.
//!
//! `helpers` says which agents a session has started and which of them work. Here each becomes
//! a row for `agent.threads`: what it was asked to do, whether it works, since when, and the
//! last thing it wrote. `agent.thread` gives the conversation of one of them, read from the
//! agent's own file as `chat.open` reads a session's (`transcript`). All of it is read; nothing
//! is typed and nothing is started.

use std::path::Path;
use std::time::SystemTime;

use serde_json::{Value, json};

use super::super::super::transcript::{self, Lines, Places};
use super::super::super::{OpError, OpResult};
use super::super::{millis, plain};
use super::helpers::{self, Helper};

/// Rows of one answer at most.
const MOST: usize = 50;

/// Characters of what an agent was asked to do, and of the last line it wrote.
const TITLE_MOST: usize = 120;
const LAST_MOST: usize = 200;

/// How much of the start of an agent's file is read for what it was asked, and how much of
/// its end for what it wrote last.
const START_BYTES: u64 = 256 * 1024;
const END_BYTES: u64 = 256 * 1024;

/// The rows for the agents of the session with the file `file`: those at work first, the one
/// that began last on top, then those that have ended, the one that ended last on top.
/// `since` and `now` as for `helpers::working`.
pub(super) fn listed(file: &Path, since: u64, now: SystemTime) -> Vec<Value> {
    let mut all = helpers::all(file, since, now).unwrap_or_default();
    all.sort_by(|a, b| {
        let newest = |agent: &Helper| match agent.working {
            true => agent.started,
            false => agent.updated,
        };
        (b.working, newest(b))
            .cmp(&(a.working, newest(a)))
            .then_with(|| a.id.cmp(&b.id))
    });
    all.truncate(MOST);
    all.iter().map(row).collect()
}

fn state(working: bool) -> &'static str {
    match working {
        true => "working",
        false => "done",
    }
}

fn row(agent: &Helper) -> Value {
    let title = agent
        .asked
        .as_deref()
        .and_then(|asked| first_line(asked, TITLE_MOST))
        .or_else(|| asked(agent.file.as_deref()?))
        .unwrap_or_default();
    let mut said = json!({
        "id": agent.id,
        "kind": match agent.run {
            Some(_) => "workflow",
            None => "agent",
        },
        "title": title,
        "state": state(agent.working),
        "started": millis(agent.started),
        "updated": millis(agent.updated),
    });
    if let Some(last) = agent.file.as_deref().and_then(last) {
        said["last"] = json!(last);
    }
    if let Some(run) = &agent.run {
        said["run"] = json!(run);
    }
    said
}

/// The first line of `text` that says something, on one line and `most` characters at most.
fn first_line(text: &str, most: usize) -> Option<String> {
    text.lines().find_map(|line| one_line(line, most))
}

fn last_line(text: &str, most: usize) -> Option<String> {
    text.lines().rev().find_map(|line| one_line(line, most))
}

fn one_line(line: &str, most: usize) -> Option<String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let line: String = words.join(" ").chars().take(most).collect();
    (!line.is_empty()).then_some(line)
}

/// What an agent was asked to do, when its record does not say: the first line of the first
/// message in its file.
fn asked(file: &Path) -> Option<String> {
    let (_, lines) = transcript::lines_between(file, Lines::Helper, 0, START_BYTES).ok()?;
    let mut reader = transcript::Reader::of(Lines::Helper);
    lines
        .iter()
        .flat_map(|(_, line)| reader.items(line))
        .find(|item| item["t"] == "user")
        .and_then(|item| first_line(item["text"].as_str()?, TITLE_MOST))
}

/// The last line of text an agent wrote, from the end of its file.
fn last(file: &Path) -> Option<String> {
    let size = std::fs::metadata(file).ok()?.len();
    let from = size.saturating_sub(END_BYTES);
    let (_, lines) = transcript::lines_between(file, Lines::Helper, from, size).ok()?;
    lines.iter().rev().find_map(|(_, line)| {
        // Most of an agent's file is what its steps brought back: only what it said itself is
        // read as a record.
        memchr::memmem::find(line, b"\"assistant\"")?;
        let entry = serde_json::from_slice::<Value>(line).ok()?;
        if entry["type"] != "assistant" {
            return None;
        }
        let blocks = entry["message"]["content"].as_array()?;
        blocks
            .iter()
            .rev()
            .filter(|block| block["type"] == "text")
            .find_map(|block| last_line(block["text"].as_str()?, LAST_MOST))
    })
}

/// `agent.thread`: the conversation of the agent `id` of the session with the file `file`, as
/// `chat.open` gives a session's: its last items, and the place before them when there is more.
/// With `before`, such a place, the part that ends there, as `chat.earlier` gives it.
pub(super) fn thread(
    file: &Path,
    since: u64,
    now: SystemTime,
    id: &str,
    before: Option<u64>,
) -> OpResult {
    // Before anything is looked for under that name.
    if !plain(id) {
        return Err(OpError::bad_request(
            "id: the id of an agent, of letters, digits, - and _",
        ));
    }
    let path = helpers::conversation(file, id)
        .ok_or_else(|| OpError::not_found("this session has no agent with that id"))?;
    let unreadable = |_| OpError::new("unavailable", "the agent's file could not be read");
    if let Some(before) = before {
        let look = |from, before| transcript::lines_between(&path, Lines::Helper, from, before);
        let page = transcript::earlier(before, Lines::Helper, look).map_err(unreadable)?;
        return Ok(json!({ "id": id, "items": page.items, "earlier": page.earlier }));
    }
    let history = transcript::history(&path, Lines::Helper, Places::Own).map_err(unreadable)?;
    let working = helpers::all(file, since, now)
        .unwrap_or_default()
        .iter()
        .any(|agent| agent.working && agent.id == id);
    Ok(json!({
        "id": id,
        "state": state(working),
        "items": history.items,
        "meta": history.meta,
        "earlier": history.earlier,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::helpers::tests::{Kept, MINUTE, millis as since};
    use super::*;

    fn record(kind: &str, uuid: &str, content: Value) -> String {
        let record = json!({
            "type": kind,
            "uuid": uuid,
            "isSidechain": true,
            "agentId": "a1",
            "timestamp": "2026-01-01T10:00:00.000Z",
            "message": { "content": content },
        });
        format!("{record}\n")
    }

    /// What an agent wrote: it was asked something, took a step and answered.
    fn said(asked: &str, answer: &str) -> String {
        [
            record("user", "u1", json!(asked)),
            record(
                "assistant",
                "s1",
                json!([
                    { "type": "text", "text": "Looking.\n" },
                    { "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "ls" } },
                ]),
            ),
            record(
                "user",
                "u2",
                json!([{ "type": "tool_result", "tool_use_id": "t1", "content": "an assistant" }]),
            ),
            record("assistant", "s2", json!([{ "type": "text", "text": answer }])),
        ]
        .concat()
    }

    #[test]
    fn the_agents_at_work_come_first_and_then_those_that_ended() {
        let kept = Kept::new();
        kept.agent_said(
            "pine",
            r#"{"agentType":"general-purpose","description":"  Count the\ttrees  "}"#,
            &said(
                "Count all trees in the garden.",
                "Four.\n\nThree pines and  a maple.\n",
            ),
        );
        kept.agent_said(
            "ash",
            r#"{"agentType":"Explore","finished":true}"#,
            &said(
                "\n\nFind the old ash.\nIt stands by the gate.",
                "By the gate.",
            ),
        );
        kept.agent("fern", r#"{"agentType":"fork","finished":true}"#);
        kept.run(
            "wf_maple",
            concat!(
                "{\"type\":\"started\",\"agentId\":\"m1\",\"label\":\"Rake the leaves\"}\n",
                "{\"type\":\"started\",\"agentId\":\"m2\"}\n",
                "{\"type\":\"result\",\"agentId\":\"m2\"}\n",
            ),
        );
        kept.in_run("wf_maple", "m1", &said("Rake them all.", "Half done."));
        let now = SystemTime::now();
        kept.wrote_at("fern", now - 2 * MINUTE);
        kept.wrote_at("ash", now - MINUTE);
        let rows = listed(&kept.file(), since(now - 10 * MINUTE), now);
        let told = |key: &'static str| {
            let said = rows.iter().map(|row| row[key].as_str().unwrap_or("-"));
            said.collect::<Vec<_>>()
        };
        // Two at work, then the rest by when they last wrote.
        assert_eq!(told("state")[..2], ["working", "working"]);
        let mut at_work = told("id")[..2].to_vec();
        at_work.sort_unstable();
        assert_eq!(at_work, ["m1", "pine"]);
        assert_eq!(told("state")[2..], ["done", "done", "done"]);
        assert_eq!(told("id")[2..], ["m2", "ash", "fern"]);
        let of = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();
        // What it was asked: its record says it, or its first message does.
        assert_eq!(of("pine")["title"], "Count the trees");
        assert_eq!(of("ash")["title"], "Find the old ash.");
        assert_eq!(of("m1")["title"], "Rake the leaves");
        assert_eq!(of("fern")["title"], "");
        // The last line it wrote, and not what a step brought back.
        assert_eq!(of("pine")["last"], "Three pines and a maple.");
        assert_eq!(of("m1")["last"], "Half done.");
        assert!(of("fern").get("last").is_none());
        assert_eq!(of("pine")["kind"], "agent");
        assert!(of("pine").get("run").is_none());
        assert_eq!(of("m1")["kind"], "workflow");
        assert_eq!(of("m1")["run"], "wf_maple");
        for row in &rows {
            assert!(row["started"].as_u64() <= row["updated"].as_u64());
            assert!(row["updated"].as_u64().is_some_and(|at| at > 0));
        }
        // As many at work as the count says.
        let counted = helpers::working(&kept.file(), since(now - 10 * MINUTE), now);
        assert_eq!(counted, Some(2));
    }

    #[test]
    fn what_is_told_is_cut() {
        let kept = Kept::new();
        let long = "tree ".repeat(100);
        kept.agent_said(
            "a1",
            r#"{"agentType":"general-purpose"}"#,
            &said(&long, &format!("First.\n{long}")),
        );
        let meta = json!({ "agentType": "general-purpose", "description": long });
        kept.agent("a2", &meta.to_string());
        for number in 0..MOST + 5 {
            kept.agent(
                &format!("more{number}"),
                r#"{"agentType":"Explore","finished":true}"#,
            );
        }
        let now = SystemTime::now();
        let rows = listed(&kept.file(), since(now - MINUTE), now);
        assert_eq!(rows.len(), MOST);
        // Those at work are among them, however many have ended.
        let of = |id: &str| rows.iter().find(|row| row["id"] == id).unwrap();
        let count = |value: &Value| value.as_str().unwrap().chars().count();
        assert_eq!(count(&of("a1")["title"]), TITLE_MOST);
        assert_eq!(count(&of("a2")["title"]), TITLE_MOST);
        assert_eq!(count(&of("a1")["last"]), LAST_MOST);
    }

    #[test]
    fn the_conversation_of_one_agent() {
        let kept = Kept::new();
        kept.agent_said(
            "pine",
            r#"{"agentType":"general-purpose"}"#,
            &said("Count the trees.", "Four."),
        );
        kept.run("wf_maple", "{\"type\":\"started\",\"agentId\":\"m1\"}\n");
        kept.in_run("wf_maple", "m1", &said("Rake them all.", "Half done."));
        let now = SystemTime::now();
        let begun = since(now - MINUTE);
        let read = thread(&kept.file(), begun, now, "pine", None).unwrap();
        assert_eq!(read["id"], "pine");
        assert_eq!(read["state"], "working");
        assert_eq!(read["earlier"], Value::Null);
        let kinds: Vec<&str> = read["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["t"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["user", "text", "tool", "done", "text"]);
        assert_eq!(read["items"][0]["text"], "Count the trees.");
        assert_eq!(read["items"][4]["text"], "Four.");
        // One of a workflow is found in its run.
        let read = thread(&kept.file(), begun, now, "m1", None).unwrap();
        assert_eq!(read["items"][4]["text"], "Half done.");
        // Long after, it is still there to read, and no longer at work.
        let later = now + 60 * MINUTE;
        let read = thread(&kept.file(), begun, later, "pine", None).unwrap();
        assert_eq!(read["state"], "done");
        // The part before a place.
        let end = std::fs::metadata(helpers::conversation(&kept.file(), "pine").unwrap())
            .unwrap()
            .len();
        let page = thread(&kept.file(), begun, now, "pine", Some(end)).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 5);
        assert_eq!(page["earlier"], Value::Null);
    }

    #[test]
    fn an_id_that_is_no_name_is_refused_and_one_that_is_not_there_is_not_found() {
        let kept = Kept::new();
        kept.agent("a1", r#"{"agentType":"general-purpose"}"#);
        // A file a path with dots would reach.
        std::fs::write(kept.file().with_file_name("agent-out.jsonl"), "{}\n").unwrap();
        let now = SystemTime::now();
        let code = |id: &str| {
            thread(&kept.file(), since(now - MINUTE), now, id, None)
                .err()
                .map(|error| error.code)
        };
        for id in ["../../agent-out", "..", "a/1", "a1.jsonl", "", "a 1"] {
            assert_eq!(code(id), Some("bad_request"), "{id}");
        }
        assert_eq!(code("a2"), Some("not_found"));
        assert_eq!(code("a1"), None);
    }
}
