//! A Codex conversation in the items every client knows (`transcript`).

use std::path::Path;

use chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};

use super::super::super::transcript::mark_lead;
use super::ask::unwrapped;

const LABEL_CHARS: usize = 120;

fn time(at: Option<u64>) -> Option<String> {
    let time = DateTime::from_timestamp_millis(i64::try_from(at?).ok()?)?;
    Some(time.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn with_time(mut item: Value, at: Option<u64>) -> Value {
    if let Some(at) = time(at) {
        item["at"] = json!(at);
    }
    item
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// One line, not too long.
fn short(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= LABEL_CHARS {
        return text;
    }
    let start: String = text.chars().take(LABEL_CHARS - 1).collect();
    format!("{}\u{2026}", start.trim_end())
}

fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

/// The files a step changes.
pub(super) fn files(item: &Value) -> Vec<String> {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|change| text(&change["path"]).map(str::to_owned))
        .collect()
}

/// The kinds of items that are steps.
fn is_step(item: &Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some(
            "commandExecution"
                | "fileChange"
                | "mcpToolCall"
                | "dynamicToolCall"
                | "collabAgentToolCall"
                | "webSearch"
                | "imageView"
                | "imageGeneration"
        )
    )
}

/// A step by what it does.
pub(in super::super::super) fn label(item: &Value) -> String {
    let words = |key: &str| text(&item[key]).unwrap_or_default().to_owned();
    short(&match item["type"].as_str().unwrap_or_default() {
        "commandExecution" => command(item),
        "fileChange" => {
            let files = files(item);
            match files.as_slice() {
                [] => "Edit files".to_owned(),
                [file] => format!("Edit {}", file_name(file)),
                [file, rest @ ..] => format!("Edit {} and {} more", file_name(file), rest.len()),
            }
        }
        "mcpToolCall" => format!("{}: {}", words("server"), words("tool").replace('_', " ")),
        "dynamicToolCall" => words("tool").replace('_', " "),
        "collabAgentToolCall" => match text(&item["prompt"]) {
            Some(prompt) => format!("Helper: {prompt}"),
            None => "Helper".to_owned(),
        },
        "webSearch" => match text(&item["query"]) {
            Some(query) => format!("Search the web: {query}"),
            None => "Search the web".to_owned(),
        },
        "imageView" => format!("Look at {}", file_name(&words("path"))),
        "imageGeneration" => "Make a picture".to_owned(),
        _ => "Step".to_owned(),
    })
}

/// Codex says what a command is for when it can tell.
fn command(item: &Value) -> String {
    let actions = item["commandActions"].as_array().map(Vec::as_slice);
    if let Some([action]) = actions {
        match action["type"].as_str() {
            Some("read") => {
                if let Some(name) = text(&action["name"]).or_else(|| text(&action["path"])) {
                    return format!("Read {}", file_name(name));
                }
            }
            Some("search") => {
                if let Some(query) = text(&action["query"]) {
                    return format!("Search: {query}");
                }
            }
            _ => {}
        }
        if let Some(command) = text(&action["command"]) {
            return command.to_owned();
        }
    }
    unwrapped(text(&item["command"]).unwrap_or("Command"))
}

fn failed(item: &Value) -> bool {
    matches!(item["status"].as_str(), Some("failed" | "declined"))
}

/// An item that began: a step is shown at once, everything else when it is
/// complete.
pub(super) fn begun(item: &Value, at: Option<u64>) -> Vec<Value> {
    let Some(id) = item["id"].as_str().filter(|_| is_step(item)) else {
        return Vec::new();
    };
    let mut step = json!({ "t": "tool", "id": id, "name": item["type"], "label": label(item) });
    let files = files(item);
    if !files.is_empty() {
        step["files"] = json!(files);
    }
    vec![with_time(step, at)]
}

/// An item that is complete. `announced`: its beginning was told before.
pub(super) fn ended(item: &Value, at: Option<u64>, announced: bool) -> Vec<Value> {
    let Some(id) = item["id"].as_str() else {
        return Vec::new();
    };
    if is_step(item) {
        let mut found = if announced {
            Vec::new()
        } else {
            begun(item, at)
        };
        found.push(json!({ "t": "done", "id": id, "error": failed(item) }));
        return found;
    }
    let note = |text: String| {
        vec![with_time(
            json!({ "t": "note", "id": id, "text": text }),
            at,
        )]
    };
    match item["type"].as_str().unwrap_or_default() {
        "userMessage" => {
            let content = item["content"].as_array().map(Vec::as_slice);
            let content = content.unwrap_or_default();
            let words: Vec<&str> = content
                .iter()
                .filter(|part| part["type"] == "text")
                .filter_map(|part| text(&part["text"]))
                .collect();
            let images = content
                .iter()
                .filter(|part| matches!(part["type"].as_str(), Some("image" | "localImage")))
                .count();
            if words.is_empty() && images == 0 {
                return Vec::new();
            }
            let mut item =
                json!({ "t": "user", "id": id, "text": words.join("\n"), "images": images });
            mark_lead(&mut item);
            vec![with_time(item, at)]
        }
        "agentMessage" | "plan" => match text(&item["text"]) {
            Some(words) => vec![with_time(
                json!({ "t": "text", "id": id, "text": words }),
                at,
            )],
            None => Vec::new(),
        },
        "contextCompaction" => note("Conversation summarized".to_owned()),
        "enteredReviewMode" => note(match text(&item["review"]) {
            Some(what) => short(&format!("Review: {what}")),
            None => "Review".to_owned(),
        }),
        _ => Vec::new(),
    }
}

/// A turn that did not end as it should.
pub(super) fn turn_ended(turn: &Value) -> Vec<Value> {
    let id = turn["id"].as_str().unwrap_or_default();
    let words = match turn["status"].as_str() {
        Some("interrupted") => "Interrupted".to_owned(),
        Some("failed") => short(text(&turn["error"]["message"]).unwrap_or("Codex stopped")),
        _ => return Vec::new(),
    };
    vec![json!({ "t": "note", "id": format!("{id}-end"), "text": words })]
}

/// A part of the history, the oldest item first.
pub(super) fn history(entries: &[Value]) -> Vec<Value> {
    entries
        .iter()
        .flat_map(|entry| {
            let item = &entry["item"];
            let started = entry["startedAtMs"].as_u64();
            if item["status"] == "inProgress" {
                begun(item, started)
            } else {
                ended(item, entry["completedAtMs"].as_u64().or(started), false)
            }
        })
        .collect()
}
