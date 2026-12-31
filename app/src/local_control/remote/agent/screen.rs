//! What an agent shows on its screen right now, in one format for every
//! agent, and what a client can ask it to do about it.
//!
//! Some things an agent only draws: a question it asks before it goes on, a
//! page of one of its menus, what it says while it works. An adapter reads
//! them off the pane's rows ([`Screen`]) and carries out what a client wants
//! ([`Task`]) with the keys that agent understands. A client never sends
//! keys for these: it names the question or the page it saw by its `id`, and
//! when the screen has moved on meanwhile nothing is pressed.

use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher as _};

use serde::Serialize;
use serde_json::Value;

use super::super::OpError;

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(in super::super) struct Screen {
    /// The agent is at its prompt and takes a message.
    pub ready: bool,
    /// What it says it is doing ("Pondering… 12s"), while it works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<Question>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub menu: Option<Menu>,
}

/// Something the agent wants to know before it goes on.
#[derive(Debug, Clone, PartialEq, Hash, Serialize)]
pub(in super::super) struct Question {
    pub id: String,
    pub about: About,
    /// "Bash command", "Edit file"; empty when it has none.
    pub title: String,
    /// What the agent is about to do, line by line; an empty line is a gap.
    pub details: Vec<String>,
    pub text: String,
    pub choices: Vec<Answer>,
    /// The id of the choice the agent's marker is on.
    pub selected: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum About {
    /// A step it needs a yes for.
    Step,
    /// The change of model that was just asked for.
    Model,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub(in super::super) struct Answer {
    pub id: u32,
    pub text: String,
    pub kind: AnswerKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum AnswerKind {
    Yes,
    No,
    Other,
}

/// A page of one of the agent's own menus.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(in super::super) struct Menu {
    /// Of the page, not of what changes on it: the same while a server
    /// connects or the marker moves.
    pub id: String,
    /// Which menu, for its first page: `connectors`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<&'static str>,
    pub title: String,
    pub subtitle: String,
    pub fields: Vec<Field>,
    pub items: Vec<Item>,
    /// The item the agent's marker is on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected: Option<usize>,
    pub text: Vec<Block>,
    /// Items of a long list that are off the page.
    pub more_above: u32,
    pub more_below: u32,
    /// An item can be opened or run.
    pub can_select: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum Mark {
    Ok,
    Warning,
    Failed,
    Off,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(in super::super) struct Item {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Mark>,
    pub name: String,
    pub detail: String,
    /// The heading it stands under, empty when the page has none.
    pub group: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(in super::super) struct Field {
    pub label: String,
    pub value: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Mark>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub(in super::super) enum Block {
    Heading(String),
    Paragraph(String),
    Bullet(String),
}

/// The same for the same content.
pub(super) fn id_of(content: &impl Hash) -> String {
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The pane an agent is in: what it shows, and its keyboard.
pub(super) trait Pane: Sync {
    /// The rows on screen and how wide they are.
    fn look(&self) -> impl Future<Output = Result<(Vec<String>, usize), OpError>> + Send;
    fn press(&self, keys: &[u8]) -> impl Future<Output = Result<(), OpError>> + Send;
    /// Types a command at the shell that waits in the pane, and Return.
    fn run(&self, command: &str) -> impl Future<Output = Result<(), OpError>> + Send {
        async move {
            self.press(command.as_bytes()).await?;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            self.press(b"\r").await
        }
    }
}

/// What a client can ask for with `agent.do`.
#[derive(Debug, Clone, PartialEq)]
pub(in super::super) enum Task {
    Answer {
        question: String,
        choice: u32,
    },
    Interrupt,
    /// Sends a message, for an agent that takes one without its prompt.
    Say(String),
    Model(String),
    Effort(String),
    /// Opens the list of the agent's connectors.
    Connectors,
    /// Opens or runs an item of a page.
    MenuPick {
        menu: String,
        item: usize,
    },
    /// The next or the previous part of a long list.
    MenuPage {
        menu: String,
        down: bool,
    },
    MenuBack {
        menu: String,
    },
    /// Out of the menu, whatever page is up.
    MenuLeave,
    /// Back to before a message. `messages` is what was sent since, the
    /// newest first, ending with that message.
    Rewind {
        messages: Vec<String>,
    },
    /// Ends the program and resumes the same conversation, in the version that is installed now.
    Restart {
        /// Also when something runs in the background, which then stops.
        stop_tasks: bool,
        /// One of all the sessions there are, not picked by hand.
        one_of_all: bool,
    },
}

/// What makes a session lead an area of work: it hands the parts to agents of its own and comes
/// back with what is done and what it needs. Said as a message, in words every agent takes; one
/// line, and short enough to be typed (`claude::act::SAID_MOST`).
pub const LEAD: &str = "From now on you lead this area of work. Split what I ask for into parts \
and hand each part to an agent of your own; run those that do not depend on each other at the \
same time, and give each a folder of its own to write in. Never open a tab or start a session \
for a part: tabs are limited and each one costs memory, and your agents run inside this session. \
Check what comes back before you count it as done. Come back to me only with what is done and \
what you need from me, in a few lines, and decide everything else yourself. Other sessions on \
this computer are reached with `varpctrl agent list`, `varpctrl agent say` and `varpctrl agent \
read`.";

/// What ends it: said to a session that leads (`leads`), as a message like [`LEAD`].
pub const UNLEAD: &str = "From now on you no longer lead: do the work yourself again, and start \
agents only where I ask for them.";

impl Task {
    pub fn from_args(args: &Value) -> Result<Self, OpError> {
        let text = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| OpError::bad_request(format!("{key}: a text is needed")))
        };
        let number = |key: &str| {
            args.get(key)
                .and_then(Value::as_u64)
                .and_then(|number| u32::try_from(number).ok())
                .ok_or_else(|| OpError::bad_request(format!("{key}: a number is needed")))
        };
        Ok(match text("do")?.as_str() {
            "answer" => Self::Answer {
                question: text("question")?,
                choice: number("choice")?,
            },
            "interrupt" => Self::Interrupt,
            "say" => Self::Say(text("text")?),
            "lead" => Self::Say(LEAD.to_owned()),
            "unlead" => Self::Say(UNLEAD.to_owned()),
            "model" => Self::Model(text("id")?),
            "effort" => Self::Effort(text("id")?),
            "connectors" => Self::Connectors,
            "menu.pick" => Self::MenuPick {
                menu: text("menu")?,
                item: number("item")? as usize,
            },
            "menu.page" => Self::MenuPage {
                menu: text("menu")?,
                down: args.get("down").and_then(Value::as_bool).unwrap_or(true),
            },
            "menu.back" => Self::MenuBack {
                menu: text("menu")?,
            },
            "menu.leave" => Self::MenuLeave,
            "restart" => {
                let flag = |key: &str| args.get(key).and_then(Value::as_bool) == Some(true);
                Self::Restart {
                    stop_tasks: flag("stop_tasks"),
                    one_of_all: flag("one_of_all"),
                }
            }
            "rewind" => {
                let messages: Vec<String> = args
                    .get("messages")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|text| Some(text.as_str()?.to_owned()))
                    .collect();
                if messages.is_empty() {
                    return Err(OpError::bad_request(
                        "messages: what was sent since, the newest first, ending with the \
                         message to go back to",
                    ));
                }
                Self::Rewind { messages }
            }
            other => {
                return Err(OpError::bad_request(format!(
                    "do: {other:?} is not something an agent can be asked"
                )));
            }
        })
    }
}

/// The screen moved on before the request came: nothing was pressed.
pub(super) fn stale() -> OpError {
    OpError::new("stale", "the agent's screen has moved on")
}
