//! What Codex asks before it goes on.
//!
//! The server sends a question to every client, with the answers it takes.
//! The first answer counts, and the question goes away everywhere. Here it
//! becomes a [`Question`] as every agent's, in the words Codex's own terminal
//! uses, and the choice a client makes becomes the server's answer.

use serde_json::{Value, json};

use super::super::screen::{About, Answer, AnswerKind, Question, id_of};
use super::state::Thread;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Asked {
    /// The server's id for it.
    pub request: Value,
    kind: Kind,
    params: Value,
    /// Of several questions asked at once, those answered: id and answer.
    given: Vec<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Command,
    Files,
    Permissions,
    Input,
    Server,
}

/// What a choice means.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Reply {
    Send(Value),
    /// There are more questions: this is what is left to ask.
    More(Asked),
}

impl Asked {
    pub fn new(method: &str, request: &Value, params: &Value) -> Option<Self> {
        let kind = match method {
            "item/commandExecution/requestApproval" => Kind::Command,
            "item/fileChange/requestApproval" => Kind::Files,
            "item/permissions/requestApproval" => Kind::Permissions,
            "item/tool/requestUserInput" => Kind::Input,
            "mcpServer/elicitation/request" => Kind::Server,
            _ => return None,
        };
        Some(Self {
            request: request.clone(),
            kind,
            params: params.clone(),
            given: Vec::new(),
        })
    }

    /// The answers the server takes, in its own form.
    fn decisions(&self) -> Vec<Value> {
        let given = self.params["availableDecisions"].as_array();
        match (given, self.kind) {
            (Some(given), _) if !given.is_empty() => given.clone(),
            (_, Kind::Files) => vec![json!("accept"), json!("acceptForSession"), json!("cancel")],
            _ => vec![json!("accept"), json!("cancel")],
        }
    }

    /// The one of several questions that is next.
    fn next(&self) -> Option<&Value> {
        self.params["questions"].as_array()?.get(self.given.len())
    }

    /// What to send for the choice `id` of the question.
    pub fn reply(&self, id: u32) -> Option<Reply> {
        let at = (id as usize).checked_sub(1)?;
        Some(match self.kind {
            Kind::Command | Kind::Files => {
                Reply::Send(json!({ "decision": self.decisions().get(at)? }))
            }
            Kind::Permissions => Reply::Send(match at {
                0 => json!({ "permissions": self.params["permissions"], "scope": "turn" }),
                1 => json!({ "permissions": self.params["permissions"], "scope": "session" }),
                2 => json!({ "permissions": {}, "scope": "turn" }),
                _ => return None,
            }),
            Kind::Input => {
                let next = self.next()?;
                let label = next["options"].as_array()?.get(at)?["label"].as_str()?;
                let mut left = self.clone();
                left.given
                    .push((next["id"].as_str()?.to_owned(), label.to_owned()));
                if left.next().is_some() {
                    return Some(Reply::More(left));
                }
                let answers: serde_json::Map<String, Value> = left
                    .given
                    .into_iter()
                    .map(|(id, label)| (id, json!({ "answers": [label] })))
                    .collect();
                Reply::Send(json!({ "answers": answers }))
            }
            Kind::Server => Reply::Send(match at {
                0 => json!({ "action": "accept", "content": {} }),
                1 => json!({ "action": "decline" }),
                _ => return None,
            }),
        })
    }
}

fn line(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// A command without the shell Codex wraps around it:
/// `/bin/zsh -lc 'ls -la'` is `ls -la`.
pub(super) fn unwrapped(command: &str) -> String {
    let inner = ["-lc ", "-c "]
        .iter()
        .find_map(|flag| {
            let (shell, inner) = command.split_once(flag)?;
            let shell = shell.trim_end();
            (shell.ends_with("sh") && !shell.contains(char::is_whitespace)).then_some(inner)
        })
        .unwrap_or(command)
        .trim();
    let quoted = |quote: char| {
        inner
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
    };
    if let Some(text) = quoted('\'') {
        text.replace("'\\''", "'").replace("'\"'\"'", "'")
    } else if let Some(text) = quoted('"') {
        text.replace("\\\"", "\"")
            .replace("\\$", "$")
            .replace("\\`", "`")
            .replace("\\\\", "\\")
    } else {
        inner.to_owned()
    }
}

/// The words of a command it would not ask for again.
fn rule(words: &Value) -> Option<String> {
    let words: Vec<&str> = words.as_array()?.iter().filter_map(Value::as_str).collect();
    Some(match words.as_slice() {
        [shell, "-lc" | "-c", script] if shell.ends_with("sh") => (*script).to_owned(),
        words => words.join(" "),
    })
}

const TELL: &str = "No, and tell Codex what to do differently";

/// A decision in words; `None` for one this app does not know.
fn words(decision: &Value, kind: Kind, host: Option<&str>) -> Option<(String, AnswerKind)> {
    use AnswerKind::{No, Yes};
    if let Some(amendment) = decision.get("acceptWithExecpolicyAmendment") {
        let rule = rule(&amendment["execpolicy_amendment"])?;
        let text = format!("Yes, and don't ask again for commands that start with `{rule}`");
        return Some((text, Yes));
    }
    if let Some(amendment) = decision.get("applyNetworkPolicyAmendment") {
        let amendment = &amendment["network_policy_amendment"];
        let host = line(&amendment["host"]).or(host).unwrap_or("this host");
        return Some(if amendment["action"] == "deny" {
            (format!("No, and block {host} in the future"), No)
        } else {
            (format!("Yes, and allow {host} in the future"), Yes)
        });
    }
    let (text, kind) = match decision.as_str()? {
        "accept" if host.is_some() => ("Yes, just this once", Yes),
        "accept" => ("Yes, proceed", Yes),
        "acceptForSession" if kind == Kind::Files => {
            ("Yes, and don't ask again for these files", Yes)
        }
        "acceptForSession" if host.is_some() => {
            ("Yes, and allow this host for this conversation", Yes)
        }
        "acceptForSession" => (
            "Yes, and don't ask again for this command in this session",
            Yes,
        ),
        "decline" => ("No, go on without it", No),
        "cancel" => (TELL, No),
        _ => return None,
    };
    Some((text.to_owned(), kind))
}

/// What a set of permissions allows, a line for each.
fn allowed(permissions: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    for (key, what) in [("read", "Read"), ("write", "Change")] {
        for path in permissions["fileSystem"][key]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(path) = line(path) {
                lines.push(format!("{what} {path}"));
            }
        }
    }
    if permissions["network"]["enabled"] == true {
        lines.push("Use the network".to_owned());
    }
    lines
}

/// The question as a client sees it. `None` for one that only Codex's own
/// terminal can take an answer to: the client shows the terminal then.
pub(super) fn question(thread: &Thread, asked: &Asked) -> Option<Question> {
    let params = &asked.params;
    let reason = line(&params["reason"]).map(str::to_owned);
    let mut details = Vec::new();
    let title;
    let text;
    let choices: Vec<(u32, String, AnswerKind)>;
    match asked.kind {
        Kind::Command | Kind::Files => {
            let host = line(&params["networkApprovalContext"]["host"]);
            if asked.kind == Kind::Files {
                title = "Edit files".to_owned();
                let files = params["itemId"]
                    .as_str()
                    .and_then(|id| thread.edits.get(id));
                details.extend(files.into_iter().flatten().cloned());
                if let Some(folder) = line(&params["grantRoot"]) {
                    details.push(format!("Allow changes in {folder}"));
                }
                text = reason.unwrap_or("Would you like to make these edits?".to_owned());
            } else if let Some(host) = host {
                title = "Network access".to_owned();
                details.push(host.to_owned());
                text = reason.unwrap_or(format!("Do you want to approve access to {host}?"));
            } else {
                title = "Run a command".to_owned();
                let command = unwrapped(line(&params["command"]).unwrap_or_default());
                details.extend(command.lines().map(str::to_owned));
                text = reason.unwrap_or("Would you like to run this command?".to_owned());
            }
            choices = (1..)
                .zip(asked.decisions())
                .filter_map(|(id, decision)| {
                    let (text, kind) = words(&decision, asked.kind, host)?;
                    Some((id, text, kind))
                })
                .collect();
        }
        Kind::Permissions => {
            title = "Permissions".to_owned();
            details = allowed(&params["permissions"]);
            text = reason.unwrap_or("Would you like to allow this?".to_owned());
            choices = vec![
                (1, "Yes, for this turn".to_owned(), AnswerKind::Yes),
                (2, "Yes, for this session".to_owned(), AnswerKind::Yes),
                (3, "No".to_owned(), AnswerKind::No),
            ];
        }
        Kind::Input => {
            let next = asked.next()?;
            let options = next["options"].as_array().filter(|all| !all.is_empty())?;
            if next["isSecret"] == true {
                return None;
            }
            title = line(&next["header"]).unwrap_or_default().to_owned();
            text = line(&next["question"])?.to_owned();
            for option in options {
                if let (Some(label), Some(more)) =
                    (line(&option["label"]), line(&option["description"]))
                {
                    details.push(format!("{label}: {more}"));
                }
            }
            choices = (1..)
                .zip(options)
                .filter_map(|(id, option)| {
                    Some((id, line(&option["label"])?.to_owned(), AnswerKind::Other))
                })
                .collect();
        }
        Kind::Server => {
            // A form to fill in, or a page to open, is for the terminal.
            let fields = params["requestedSchema"]["properties"].as_object();
            if params["mode"] != "form" || fields.is_some_and(|fields| !fields.is_empty()) {
                return None;
            }
            title = line(&params["serverName"]).unwrap_or_default().to_owned();
            text = line(&params["message"])?.to_owned();
            choices = vec![
                (1, "Yes".to_owned(), AnswerKind::Yes),
                (2, "No".to_owned(), AnswerKind::No),
            ];
        }
    }
    let selected = choices.first()?.0;
    Some(Question {
        id: id_of(&(&thread.id, asked.request.to_string(), asked.given.len())),
        about: About::Step,
        title,
        details,
        text,
        choices: choices
            .into_iter()
            .map(|(id, text, kind)| Answer { id, text, kind })
            .collect(),
        selected,
    })
}
