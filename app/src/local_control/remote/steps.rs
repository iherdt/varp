//! `chat.step`: one step of an open conversation in full, for a client that lets a person look
//! into it: what the agent asked for (a command, a file, a question to a tool), what came back,
//! and what it changed. The answer is made of parts a client only has to draw, whatever the tool
//! and whichever the agent:
//!
//! ```text
//! {"name": "Bash", "label": "Run the tests", "done": true, "error": false, "images": 0,
//!  "parts": [{"title": "Command", "kind": "shell", "text": "cargo test"},
//!            {"title": "Output", "kind": "output", "text": "...", "left_out": 1200}]}
//! ```
//!
//! Kinds: `shell`, `output`, `text`, `path` and `diff` (every line begins with `+`, `-`, a space,
//! or `@@` between two places). `left_out`: how many characters more there are.

use serde_json::{Map, Value, json};

use super::{OpError, OpResult, chat, pictures, transcript};

/// Characters of one part at most.
const PART_LIMIT: usize = 150_000;

pub(super) async fn step(source: chat::Source, args: Value) -> OpResult {
    let id = args["id"]
        .as_str()
        .filter(|id| pictures::valid(id))
        .ok_or_else(|| OpError::bad_request("id: the id of a step"))?
        .to_owned();
    if let chat::Source::Codex(past) = &source {
        let item = past.item(&id).await?;
        return Ok(of_codex(&item));
    }
    tokio::task::spawn_blocking(move || {
        let lines = source.records_of(&id);
        in_records(&lines, &id)
            .ok_or_else(|| OpError::not_found("that step is not in the session's file"))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the step cannot be read"))?
}

fn part(title: &str, kind: &str, text: &str) -> Value {
    let mut part = json!({ "title": title, "kind": kind });
    let mut end = text.len();
    if let Some((at, _)) = text.char_indices().nth(PART_LIMIT) {
        part["left_out"] = json!(text[at..].chars().count());
        end = at;
    }
    part["text"] = json!(text[..end]);
    part
}

/// The step `id` from the records that name it: the one with the call, and the one with what came
/// back, when it has ended.
fn in_records(lines: &[Vec<u8>], id: &str) -> Option<Value> {
    let mut call: Option<(String, Value)> = None;
    let mut result: Option<(Value, Value)> = None;
    for line in lines {
        let Ok(mut entry) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let kind = entry["type"].as_str().unwrap_or_default().to_owned();
        let extra = entry["toolUseResult"].take();
        let Some(blocks) = entry["message"]["content"].as_array_mut() else {
            continue;
        };
        for block in blocks {
            match (kind.as_str(), block["type"].as_str()) {
                ("assistant", Some("tool_use")) if block["id"] == id => {
                    let name = block["name"].as_str().unwrap_or("Tool").to_owned();
                    call = Some((name, block["input"].take()));
                }
                ("user", Some("tool_result")) if block["tool_use_id"] == id => {
                    result = Some((block.take(), extra.clone()));
                }
                _ => {}
            }
        }
    }
    let (name, input) = call?;
    let mut parts = asked(&name, &input);
    let (mut error, mut images) = (false, 0);
    if let Some((block, extra)) = &result {
        error = block["is_error"].as_bool().unwrap_or(false);
        images = pictures::images(&block["content"]).count();
        parts.extend(came_back(&name, &input, block, extra, error, images));
    }
    Some(json!({
        "name": transcript::pretty(&name),
        "label": transcript::label(&name, &input),
        "done": result.is_some(),
        "error": error,
        "images": images,
        "parts": parts,
    }))
}

fn asked(name: &str, input: &Value) -> Vec<Value> {
    let text = |key: &str| input[key].as_str().filter(|text| !text.is_empty());
    match name {
        "Bash" => {
            let title = match input["run_in_background"].as_bool() {
                Some(true) => "Command, in the background",
                _ => "Command",
            };
            vec![part(title, "shell", text("command").unwrap_or_default())]
        }
        "Read" | "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            let path = text("file_path").or(text("notebook_path"));
            let mut file = path.unwrap_or_default().to_owned();
            if let Some(from) = input["offset"].as_u64() {
                file += &match input["limit"].as_u64() {
                    Some(count) => format!(", lines {from} to {}", from + count.max(1) - 1),
                    None => format!(", from line {from}"),
                };
            }
            vec![part("File", "path", &file)]
        }
        // What a helper is told, and its answer, are words.
        "Agent" | "Task" => text("prompt")
            .map(|prompt| part("Task", "text", prompt))
            .into_iter()
            .collect(),
        _ => {
            let words = fields(input);
            (!words.is_empty())
                .then(|| part("Input", "text", &words))
                .into_iter()
                .collect()
        }
    }
}

/// The members of an input, a line each; longer texts and lists below their name.
fn fields(input: &Value) -> String {
    let empty = Map::new();
    let line = |(key, value): (&String, &Value)| {
        let key = key.replace('_', " ");
        match value {
            Value::Null => None,
            Value::String(text) if text.contains('\n') => Some(format!("{key}:\n{text}")),
            Value::String(text) => Some(format!("{key}: {text}")),
            Value::Bool(_) | Value::Number(_) => Some(format!("{key}: {value}")),
            other => serde_json::to_string_pretty(other)
                .ok()
                .map(|text| format!("{key}: {text}")),
        }
    };
    input
        .as_object()
        .unwrap_or(&empty)
        .iter()
        .filter_map(line)
        .collect::<Vec<_>>()
        .join("\n")
}

fn came_back(
    name: &str,
    input: &Value,
    block: &Value,
    extra: &Value,
    error: bool,
    images: usize,
) -> Vec<Value> {
    let said = match &block["content"] {
        Value::String(text) => text.clone(),
        content => content
            .as_array()
            .into_iter()
            .flatten()
            // A search for tools comes back with their names.
            .filter_map(|block| block["text"].as_str().or(block["tool_name"].as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
    };
    let said = transcript::without_escapes(&transcript::without_reminders(&said));
    let said = said.trim_end();
    let mut parts = Vec::new();
    let changes = match name {
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => {
            let made = diff(&extra["structuredPatch"]);
            if made.is_empty() && !error {
                written(input)
            } else {
                made
            }
        }
        _ => String::new(),
    };
    if !changes.is_empty() {
        parts.push(part("Change", "diff", &changes));
    }
    // That a change was made is what the change says.
    if error {
        parts.push(part("Error", "output", said));
    } else if changes.is_empty() && !(said.is_empty() && images > 0) {
        let (title, kind) = match name {
            "Read" => ("Content", "output"),
            "Agent" | "Task" => ("Answer", "text"),
            _ => ("Output", "output"),
        };
        parts.push(part(
            title,
            kind,
            if said.is_empty() { "(nothing)" } else { said },
        ));
    }
    // A command that changed files: Claude Code notes what.
    for file in extra["bashEditDiff"]["files"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let made = diff(&file["hunks"]);
        if let (Some(path), false) = (file["filePath"].as_str(), made.is_empty()) {
            let name = path.rsplit('/').next().unwrap_or(path);
            parts.push(part(&format!("Changed {name}"), "diff", &made));
        }
    }
    parts
}

fn diff(hunks: &Value) -> String {
    let mut out = String::new();
    for (index, hunk) in hunks.as_array().into_iter().flatten().enumerate() {
        if index > 0 {
            out.push_str("@@\n");
        }
        for line in hunk["lines"].as_array().into_iter().flatten() {
            if let Some(line) = line.as_str() {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// A change without a record of its lines: from what was asked for.
fn written(input: &Value) -> String {
    let lines = |mark: char, text: &Value| {
        let text = text.as_str().unwrap_or_default();
        text.lines()
            .map(|line| format!("{mark}{line}\n"))
            .collect::<String>()
    };
    let one =
        |change: &Value| lines('-', &change["old_string"]) + &lines('+', &change["new_string"]);
    match input["edits"].as_array() {
        Some(edits) => edits.iter().map(one).collect::<Vec<_>>().join("@@\n"),
        None if input["old_string"].is_string() => one(input),
        None => lines('+', &input["content"]) + &lines('+', &input["new_source"]),
    }
}

fn of_codex(item: &Value) -> Value {
    let text = |key: &str| item[key].as_str().filter(|text| !text.is_empty());
    let mut parts = Vec::new();
    match item["type"].as_str().unwrap_or_default() {
        "commandExecution" => {
            parts.push(part(
                "Command",
                "shell",
                text("command").unwrap_or_default(),
            ));
            if let Some(output) = text("aggregatedOutput") {
                parts.push(part(
                    "Output",
                    "output",
                    transcript::without_escapes(output).trim_end(),
                ));
            }
        }
        "fileChange" => {
            for change in item["changes"].as_array().into_iter().flatten() {
                let path = change["path"].as_str().unwrap_or("a file");
                let name = path.rsplit('/').next().unwrap_or(path);
                parts.push(part(
                    &format!("Changed {name}"),
                    "diff",
                    change["diff"].as_str().unwrap_or_default(),
                ));
            }
        }
        _ => {
            for (title, key) in [
                ("Input", "arguments"),
                ("Input", "query"),
                ("Task", "prompt"),
            ] {
                match &item[key] {
                    Value::Null => {}
                    Value::String(words) => parts.push(part(title, "text", words)),
                    other => parts.push(part(title, "text", &fields(other))),
                }
            }
            for key in ["result", "error"] {
                let words = match &item[key] {
                    Value::Null => continue,
                    Value::String(words) => words.clone(),
                    other => {
                        let said: Vec<&str> = other["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|block| block["text"].as_str())
                            .collect();
                        if said.is_empty() {
                            fields(other)
                        } else {
                            said.join("\n")
                        }
                    }
                };
                let title = if key == "error" { "Error" } else { "Output" };
                parts.push(part(title, "output", &words));
            }
        }
    }
    let status = item["status"].as_str().unwrap_or("completed");
    json!({
        "name": item["type"],
        "label": super::agent::codex::label(item),
        "done": status != "inProgress",
        "error": matches!(status, "failed" | "declined"),
        "images": 0,
        "parts": parts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(entries: &[Value]) -> Vec<Vec<u8>> {
        entries
            .iter()
            .map(|entry| entry.to_string().into_bytes())
            .collect()
    }

    fn call(name: &str, input: Value) -> Value {
        json!({"type": "assistant", "uuid": "a", "message": {"content": [
            {"type": "text", "text": "Now"}, {"type": "tool_use", "id": "toolu_01", "name": name, "input": input},
            {"type": "tool_use", "id": "toolu_02", "name": "Bash", "input": {"command": "other"}}]}})
    }

    fn back(content: Value, error: bool, extra: Value) -> Value {
        json!({"type": "user", "uuid": "u", "toolUseResult": extra, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_01", "is_error": error, "content": content}]}})
    }

    fn seen(step: &Value) -> Vec<(&str, &str, &str)> {
        let of = |part: &'_ Value, key: &str| part[key].as_str().unwrap().to_owned();
        step["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| {
                let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
                (
                    leak(of(part, "title")),
                    leak(of(part, "kind")),
                    leak(of(part, "text")),
                )
            })
            .collect()
    }

    #[test]
    fn a_command_with_its_output_and_what_it_changed() {
        let bash = call(
            "Bash",
            json!({"command": "ls -la", "description": "List the files"}),
        );
        let running = in_records(&lines(&[bash.clone()]), "toolu_01").unwrap();
        assert_eq!(
            (&running["done"], &running["label"]),
            (&json!(false), &json!("List the files"))
        );
        assert_eq!(seen(&running), [("Command", "shell", "ls -la")]);

        let done = back(
            json!(
                "\u{1b}[1mtotal\u{1b}[0m 8\n<system-reminder>not for a person</system-reminder>\nREADME.md\n"
            ),
            false,
            json!({"stdout": "", "bashEditDiff": {"files": [{"filePath": "/a/b.txt", "hunks": [
                {"lines": [" one", "-two", "+2"]}, {"lines": ["+end"]}]}]}}),
        );
        let step = in_records(&lines(&[done, bash]), "toolu_01").unwrap();
        assert_eq!(
            (&step["done"], &step["error"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(
            seen(&step),
            [
                ("Command", "shell", "ls -la"),
                ("Output", "output", "total 8\nREADME.md"),
                ("Changed b.txt", "diff", " one\n-two\n+2\n@@\n+end\n"),
            ]
        );
        assert!(in_records(&lines(&[call("Bash", json!({}))]), "toolu_09").is_none());
    }

    #[test]
    fn a_change_of_a_file_and_one_that_failed() {
        let edit = call(
            "Edit",
            json!({"file_path": "/a/b.rs", "old_string": "x\ny", "new_string": "z"}),
        );
        let made = back(json!("The file has been updated."), false, Value::Null);
        let step = in_records(&lines(&[edit.clone(), made]), "toolu_01").unwrap();
        assert_eq!(
            seen(&step),
            [
                ("File", "path", "/a/b.rs"),
                ("Change", "diff", "-x\n-y\n+z\n")
            ]
        );
        let failed = back(json!("String to replace not found"), true, Value::Null);
        let step = in_records(&lines(&[edit, failed]), "toolu_01").unwrap();
        assert_eq!(step["error"], true);
        assert_eq!(
            seen(&step),
            [
                ("File", "path", "/a/b.rs"),
                ("Error", "output", "String to replace not found")
            ]
        );
    }

    #[test]
    fn a_picture_and_a_tool_of_somebody_elses() {
        let read = call(
            "Read",
            json!({"file_path": "/a/b.png", "offset": 10, "limit": 5}),
        );
        let picture = json!([{"type": "image", "source": {"data": "AAAA"}}]);
        let step = in_records(
            &lines(&[read, back(picture, false, Value::Null)]),
            "toolu_01",
        )
        .unwrap();
        assert_eq!(step["images"], 1);
        assert_eq!(seen(&step), [("File", "path", "/a/b.png, lines 10 to 14")]);

        let mail = call(
            "mcp__gmail__send_mail",
            json!({"to": "a@b.c", "body": "one\ntwo", "tags": ["x"], "cc": null}),
        );
        let step = in_records(
            &lines(&[
                mail,
                back(json!([{"type": "text", "text": ""}]), false, Value::Null),
            ]),
            "toolu_01",
        )
        .unwrap();
        assert_eq!(step["name"], "send mail");
        assert_eq!(
            seen(&step),
            [
                (
                    "Input",
                    "text",
                    "body:\none\ntwo\ntags: [\n  \"x\"\n]\nto: a@b.c"
                ),
                ("Output", "output", "(nothing)"),
            ]
        );

        // What a search for tools has found.
        let search = call("ToolSearch", json!({"query": "select:WebFetch,WebSearch"}));
        let found = json!([
            {"type": "tool_reference", "tool_name": "WebFetch"},
            {"type": "tool_reference", "tool_name": "WebSearch"},
        ]);
        let step = in_records(
            &lines(&[search, back(found, false, Value::Null)]),
            "toolu_01",
        )
        .unwrap();
        assert_eq!(seen(&step)[1], ("Output", "output", "WebFetch\nWebSearch"));
    }

    #[test]
    fn a_very_long_output_is_cut_and_says_so() {
        let long = part("Output", "output", &"\u{e4}".repeat(PART_LIMIT + 7));
        assert_eq!(long["left_out"], 7);
        assert_eq!(long["text"].as_str().unwrap().chars().count(), PART_LIMIT);
        assert!(part("Output", "output", "short")["left_out"].is_null());
    }

    #[test]
    fn a_step_of_codex() {
        let ran = json!({"type": "commandExecution", "id": "s1", "command": "cargo test", "status": "completed", "aggregatedOutput": "ok\n"});
        let step = of_codex(&ran);
        assert_eq!(
            seen(&step),
            [
                ("Command", "shell", "cargo test"),
                ("Output", "output", "ok")
            ]
        );
        let changed = json!({"type": "fileChange", "id": "f1", "status": "declined", "changes": [{"path": "/x/a.txt", "diff": "+a\n"}]});
        let step = of_codex(&changed);
        assert_eq!(
            (&step["error"], seen(&step)),
            (&json!(true), vec![("Changed a.txt", "diff", "+a\n")])
        );
    }
}
