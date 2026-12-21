//! What a Live Activity shows of a Claude Code session besides its phase: the
//! task it works on and how many of its tasks are done, the step it takes
//! now, what comes next, the model, and when it asks, its question and the
//! answers it offers.
//!
//! All of it is in the session's conversation file. The file is read from
//! where the last look stopped, so a long conversation is read once: the
//! first look reads all of it for the tasks made earlier, which may still be
//! open. Tasks come from `TaskCreate` and `TaskUpdate`, or from the list
//! `TodoWrite` hands over whole. What is shown is sealed for the phone; the
//! relay passes on what it cannot read.

use std::fs::File;
use std::io::{BufRead as _, BufReader, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

/// A step or a task is shown up to this many characters.
const LONGEST: usize = 90;
/// A question, up to this many.
const LONGEST_QUESTION: usize = 300;
/// At most this many answers are offered.
const MOST_CHOICES: usize = 3;

#[derive(Debug, Clone)]
struct Task {
    id: String,
    subject: String,
    /// The task in the words of one who does it ("Running the tests").
    active: Option<String>,
    status: String,
    /// Made or changed since the activity began.
    touched: bool,
}

/// What has been read of one conversation.
#[derive(Debug)]
pub(super) struct Progress {
    file: PathBuf,
    offset: u64,
    /// Where the file ended when the activity began: what comes after is this turn.
    start: u64,
    tasks: Vec<Task>,
    made: u32,
    step: Option<String>,
    model: Option<String>,
    choices: Vec<String>,
    /// The id of the question's tool call: its result is the answer.
    asked: Option<String>,
    /// The question asked, while its answers are offered.
    question: Option<String>,
}

/// What the activity shows, sealed for the phone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Default)]
pub(super) struct Shown {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    pub done: usize,
    pub total: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// This Mac's name.
    pub host: String,
}

impl Progress {
    /// From the end of the file as it is now.
    pub(super) fn of(file: PathBuf) -> Self {
        let start = std::fs::metadata(&file).map(|meta| meta.len()).unwrap_or(0);
        Self {
            file,
            offset: 0,
            start,
            tasks: Vec::new(),
            made: 0,
            step: None,
            model: None,
            choices: Vec::new(),
            asked: None,
            question: None,
        }
    }

    /// Reads what was added since the last look. Only whole lines: one that
    /// is still being written is read next time.
    pub(super) fn read(&mut self) {
        let Ok(mut file) = File::open(&self.file) else {
            return;
        };
        let Ok(size) = file.metadata().map(|meta| meta.len()) else {
            return;
        };
        if size < self.offset {
            // Written anew: read it again from the start.
            *self = Self::of(self.file.clone());
            self.start = 0;
        }
        if file.seek(SeekFrom::Start(self.offset)).is_err() {
            return;
        }
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        loop {
            line.clear();
            let Ok(read) = reader.read_line(&mut line) else {
                return;
            };
            if read == 0 || !line.ends_with('\n') {
                return;
            }
            let at = self.offset;
            self.offset += read as u64;
            self.line(&line, at >= self.start);
        }
    }

    /// Whether a user line answers the question or is a new message, not only the result of
    /// another tool call.
    fn ends_question(&self, content: &Value) -> bool {
        let Some(parts) = content.as_array() else {
            return true;
        };
        parts.iter().any(|part| {
            part["type"] != "tool_result"
                || self.asked.is_none()
                || part["tool_use_id"].as_str() == self.asked.as_deref()
        })
    }

    fn line(&mut self, line: &str, now: bool) {
        // A far conversation's earlier lines come with their place in front: "123\t{…}".
        let line = match line.split_once('\t') {
            Some((place, rest)) if !place.is_empty() && place.bytes().all(|byte| byte.is_ascii_digit()) => rest,
            _ => line,
        };
        // Most lines say nothing that is shown: those are not parsed.
        let user = line.contains("\"type\":\"user\"");
        if !user && !line.contains("\"tool_use\"") && !line.contains("\"model\"") {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let message = &value["message"];
        if message["role"] != "assistant" {
            if now && message["role"] == "user" && value["type"] == "user" && self.ends_question(&message["content"]) {
                // An answer or a new message ends the question's answers. The results of
                // other calls made alongside the question do not.
                self.choices.clear();
                self.asked = None;
                self.question = None;
            }
            return;
        }
        if let Some(model) = message["model"].as_str().filter(|model| model.starts_with("claude")) {
            self.model = Some(model_name(model));
        }
        let Some(parts) = message["content"].as_array() else {
            return;
        };
        for part in parts {
            if part["type"] != "tool_use" {
                continue;
            }
            let input = &part["input"];
            match part["name"].as_str().unwrap_or_default() {
                "TaskCreate" => {
                    self.made += 1;
                    self.tasks.push(Task {
                        id: self.made.to_string(),
                        subject: short(input["subject"].as_str().unwrap_or_default(), LONGEST),
                        active: input["activeForm"].as_str().map(|text| short(text, LONGEST)),
                        status: "pending".to_owned(),
                        touched: now,
                    });
                }
                "TaskUpdate" => {
                    let id = match &input["taskId"] {
                        Value::String(id) => id.clone(),
                        Value::Number(id) => id.to_string(),
                        _ => continue,
                    };
                    if let Some(task) = self.tasks.iter_mut().find(|task| task.id == id) {
                        if let Some(status) = input["status"].as_str() {
                            task.status = status.to_owned();
                        }
                        if let Some(subject) = input["subject"].as_str() {
                            task.subject = short(subject, LONGEST);
                        }
                        if let Some(active) = input["activeForm"].as_str() {
                            task.active = Some(short(active, LONGEST));
                        }
                        task.touched |= now;
                    }
                }
                "TodoWrite" => {
                    // The whole list, each time.
                    let Some(todos) = input["todos"].as_array() else { continue };
                    self.made = 0;
                    self.tasks = todos
                        .iter()
                        .map(|todo| {
                            self.made += 1;
                            Task {
                                id: format!("todo-{}", self.made),
                                subject: short(todo["content"].as_str().unwrap_or_default(), LONGEST),
                                active: todo["activeForm"].as_str().map(|text| short(text, LONGEST)),
                                status: todo["status"].as_str().unwrap_or("pending").to_owned(),
                                touched: now,
                            }
                        })
                        .collect();
                }
                "AskUserQuestion" => {
                    self.asked = part["id"].as_str().map(str::to_owned);
                    let first = &input["questions"][0];
                    self.question = first["question"].as_str().map(|text| short(text, LONGEST));
                    self.choices = first["options"]
                        .as_array()
                        .map(|options| {
                            options
                                .iter()
                                .filter_map(|option| option["label"].as_str())
                                .take(MOST_CHOICES)
                                .map(|label| short(label, 40))
                                .collect()
                        })
                        .unwrap_or_default();
                    if now {
                        self.step = first["question"].as_str().map(|text| short(text, LONGEST));
                    }
                }
                name => {
                    if now {
                        self.step = step(name, input);
                    }
                }
            }
        }
    }

    /// The question still waiting for one of its answers.
    pub(super) fn question(&self) -> Option<String> {
        self.question.clone().filter(|_| !self.choices.is_empty())
    }

    /// What is shown now, for a session that does `phase`.
    pub(super) fn shown(&self, phase: &str, words: Option<String>, host: &str) -> Shown {
        // The tasks of this turn: those made or changed in it, and those still open.
        let tasks: Vec<&Task> = self
            .tasks
            .iter()
            .filter(|task| task.status != "deleted")
            .filter(|task| task.touched || task.status != "completed")
            .collect();
        let tasks = if tasks.iter().any(|task| task.touched) { tasks } else { Vec::new() };
        let doing = tasks.iter().find(|task| task.status == "in_progress");
        let next = tasks
            .iter()
            .find(|task| task.status == "pending")
            .map(|task| task.subject.clone());
        let mut shown = Shown {
            task: doing.map(|task| task.active.clone().unwrap_or_else(|| task.subject.clone())),
            step: self.step.clone(),
            next,
            done: tasks.iter().filter(|task| task.status == "completed").count(),
            total: tasks.len(),
            model: self.model.clone(),
            host: host.to_owned(),
            ..Shown::default()
        };
        match phase {
            "asking" => {
                shown.question = words.map(|text| short(&text, LONGEST_QUESTION));
                shown.choices = self.choices.clone();
            }
            "done" => shown.answer = words.map(|text| short(&text, LONGEST_QUESTION)),
            _ => {}
        }
        shown
    }
}

/// A step in a few words: what the tool does, and to what.
fn step(tool: &str, input: &Value) -> Option<String> {
    let text = |key: &str| input[key].as_str().filter(|text| !text.trim().is_empty());
    let file = |key: &str| {
        text(key).map(|path| Path::new(path).file_name().map_or(path.to_owned(), |name| name.to_string_lossy().into_owned()))
    };
    let said = match tool {
        "Bash" => text("description").or_else(|| text("command")).map(str::to_owned),
        "Edit" | "MultiEdit" => file("file_path").map(|name| format!("Editing {name}")),
        "Write" => file("file_path").map(|name| format!("Writing {name}")),
        "NotebookEdit" => file("notebook_path").map(|name| format!("Editing {name}")),
        "Read" => file("file_path").map(|name| format!("Reading {name}")),
        "Grep" | "Glob" => Some("Searching the files".to_owned()),
        "WebSearch" => text("query").map(|query| format!("Searching the web: {query}")),
        "WebFetch" => Some("Reading a web page".to_owned()),
        "Agent" | "Task" => text("description").map(|what| format!("Agent: {what}")),
        "Skill" => text("skill").map(|skill| format!("Using {skill}")),
        "ToolSearch" | "TaskStop" | "TaskList" | "TaskGet" => None,
        other => match other.strip_prefix("mcp__") {
            Some(rest) => {
                let mut parts = rest.splitn(2, "__");
                let server = parts.next().unwrap_or_default();
                let tool = parts.next().unwrap_or(server);
                Some(format!("{} ({server})", tool.replace('_', " ")))
            }
            None => Some(other.to_owned()),
        },
    }?;
    let said = said.lines().next().unwrap_or_default().trim().to_owned();
    (!said.is_empty()).then(|| short(&said, LONGEST))
}

/// "claude-opus-5-5" as "Opus 5.5".
fn model_name(id: &str) -> String {
    let rest = id.trim_start_matches("claude-");
    let mut parts = rest.split('-').filter(|part| !part.chars().all(|c| c.is_ascii_digit()) || part.len() <= 2);
    let Some(family) = parts.next() else { return id.to_owned() };
    let numbers: Vec<&str> = parts.filter(|part| part.chars().all(|c| c.is_ascii_digit())).collect();
    // By characters, not bytes: a model id is text from a file and may be anything.
    let mut letters = family.chars();
    let Some(first) = letters.next() else { return id.to_owned() };
    let mut name = first.to_uppercase().collect::<String>() + letters.as_str();
    if !numbers.is_empty() {
        name.push(' ');
        name.push_str(&numbers.join("."));
    }
    name
}

fn short(text: &str, most: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.char_indices().nth(most - 1) {
        Some((end, _)) => format!("{}\u{2026}", text[..end].trim_end()),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn line(value: Value) -> String {
        value.to_string() + "\n"
    }

    fn tool(name: &str, input: Value) -> String {
        line(serde_json::json!({ "type": "assistant", "message": { "role": "assistant", "model": "claude-opus-5-5",
            "content": [{ "type": "tool_use", "id": "t", "name": name, "input": input }] } }))
    }

    #[test]
    fn the_tasks_of_this_turn_and_the_step_are_shown() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("s.jsonl");
        let mut file = File::create(&path).expect("a file");
        // An earlier turn: one task done then, one still open.
        file.write_all(tool("TaskCreate", serde_json::json!({ "subject": "Old work" })).as_bytes()).unwrap();
        file.write_all(tool("TaskUpdate", serde_json::json!({ "taskId": "1", "status": "completed" })).as_bytes()).unwrap();
        file.write_all(tool("TaskCreate", serde_json::json!({ "subject": "Still open" })).as_bytes()).unwrap();
        let mut progress = Progress::of(path.clone());
        progress.read();
        // Nothing of this turn yet: no tasks shown.
        assert_eq!(progress.shown("working", None, "mini").total, 0);
        file.write_all(tool("TaskCreate", serde_json::json!({ "subject": "Run the tests", "activeForm": "Running the tests" })).as_bytes()).unwrap();
        file.write_all(tool("TaskCreate", serde_json::json!({ "subject": "Update the docs" })).as_bytes()).unwrap();
        file.write_all(tool("TaskUpdate", serde_json::json!({ "taskId": "3", "status": "in_progress" })).as_bytes()).unwrap();
        file.write_all(tool("Bash", serde_json::json!({ "command": "cargo test", "description": "Run the push tests" })).as_bytes()).unwrap();
        file.write_all(b"{\"half\": ").unwrap();
        progress.read();
        let shown = progress.shown("working", None, "mini");
        assert_eq!(shown.task.as_deref(), Some("Running the tests"));
        assert_eq!(shown.step.as_deref(), Some("Run the push tests"));
        assert_eq!(shown.next.as_deref(), Some("Still open"));
        assert_eq!((shown.done, shown.total), (0, 3));
        assert_eq!(shown.model.as_deref(), Some("Opus 5.5"));
        file.write_all(b"1}\n").unwrap();
        file.write_all(tool("TaskUpdate", serde_json::json!({ "taskId": "3", "status": "completed" })).as_bytes()).unwrap();
        file.write_all(tool("Edit", serde_json::json!({ "file_path": "/a/b/TerminalScreen.swift" })).as_bytes()).unwrap();
        progress.read();
        let shown = progress.shown("working", None, "mini");
        assert_eq!((shown.done, shown.total), (1, 3));
        assert_eq!(shown.task, None);
        assert_eq!(shown.step.as_deref(), Some("Editing TerminalScreen.swift"));
    }

    #[test]
    fn a_question_offers_its_answers() {
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("s.jsonl");
        File::create(&path).unwrap();
        let mut progress = Progress::of(path.clone());
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(tool("AskUserQuestion", serde_json::json!({ "questions": [{ "question": "Which draft?",
            "options": [{ "label": "First" }, { "label": "Second" }, { "label": "Third" }, { "label": "Fourth" }] }] })).as_bytes()).unwrap();
        progress.read();
        let shown = progress.shown("asking", Some("Which draft?".to_owned()), "mini");
        assert_eq!(shown.question.as_deref(), Some("Which draft?"));
        assert_eq!(shown.choices, vec!["First", "Second", "Third"]);
        assert!(progress.shown("working", None, "mini").choices.is_empty());
        // The result of a call made alongside the question leaves its answers.
        file.write_all(line(serde_json::json!({ "type": "user", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "other", "content": "ready" }] } })).as_bytes()).unwrap();
        progress.read();
        assert_eq!(progress.shown("asking", None, "mini").choices, vec!["First", "Second", "Third"]);
        file.write_all(line(serde_json::json!({ "type": "user", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "t", "content": "First" }] } })).as_bytes()).unwrap();
        progress.read();
        assert!(progress.shown("asking", None, "mini").choices.is_empty());
        file.write_all(line(serde_json::json!({ "type": "user", "message": { "role": "user", "content": "First" } })).as_bytes()).unwrap();
        progress.read();
        assert!(progress.shown("asking", None, "mini").choices.is_empty());
        let sealed = serde_json::to_string(&progress.shown("done", Some("Both are in out/.".to_owned()), "mini")).unwrap();
        assert!(sealed.contains("\"answer\":\"Both are in out/.\""));
        assert!(!sealed.contains("question"));
    }

    #[test]
    fn a_far_copy_asked_before_it_began_still_offers_the_answers() {
        // A far copy's earlier lines carry their place in front; the question was asked
        // before the copy was made.
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("feed");
        let asked = tool("AskUserQuestion", serde_json::json!({ "questions": [{ "question": "Which tree?",
            "options": [{ "label": "Maple" }, { "label": "Birch" }] }] }));
        std::fs::write(&path, format!("0\t{{\"varp\":\"start\"}}\n5123\t{asked}\n{{\"varp\":\"history\"}}\n")).unwrap();
        let mut progress = Progress::of(path.clone());
        progress.read();
        assert_eq!(progress.shown("asking", None, "mini").choices, vec!["Maple", "Birch"]);
        assert_eq!(progress.question().as_deref(), Some("Which tree?"));
    }

    #[test]
    fn steps_and_models_in_few_words() {
        assert_eq!(model_name("claude-opus-5-5"), "Opus 5.5");
        assert_eq!(model_name("claude-fable-5-2"), "Fable 5.2");
        assert_eq!(model_name("claude-sonnet-4-5-20250929"), "Sonnet 4.5");
        assert_eq!(step("mcp__claude-relay__send_note", &Value::Null).as_deref(), Some("send note (claude-relay)"));
        assert_eq!(step("ToolSearch", &Value::Null), None);
        assert_eq!(step("Bash", &serde_json::json!({ "command": "ls\nmore" })).as_deref(), Some("ls"));
        assert_eq!(short(&"a ".repeat(100), 10).chars().count(), 10);
    }
}
