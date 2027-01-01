//! `varpctrl agent`: the sessions of agents that Varp's tabs show, for a session or a script
//! that wants to work with them (this fork; see PATCHES.md).
//!
//! A session that leads an area of work hands parts of it to other sessions and reads what came
//! of them. It needs three things for that, and nothing that depends on which agent runs where:
//! to see who is there (`list`), to say something to one of them (`say`) and to read its answer
//! (`read`). `start` opens a tab for a session that is not shown yet. `lead` makes a session
//! one that leads, which Varp remembers and `list` says, and `lead --stop` ends that.
//!
//! A session hands work to agents of its own as well, which have no tab. `threads` lists what
//! they do, `thread` prints what one of them answered last, and `plan` prints the plan a session
//! wrote for its person to look at. These three only read.
//!
//! All of it goes through the socket Varp keeps for its phones (`remote-<channel>.sock` beside
//! the control socket), with the operations a phone uses: `sessions`, `agent.do`, `chat.open`,
//! `agent.threads`, `agent.thread`, `agent.plan` and `layout.open`. Nothing is typed from here:
//! Varp types a message itself, and only at a prompt that is free.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use clap::Subcommand;
use local_control::protocol::{ControlError, ErrorCode};
use serde_json::{Value, json};

use super::output::{write_json, write_json_line};
use crate::agent::OutputFormat;

/// Commands for the sessions of agents in Varp's tabs.
#[derive(Debug, Clone, Subcommand)]
pub enum AgentCommand {
    /// List the agents' sessions that Varp's tabs show: name, agent, what each is doing.
    List,

    /// Send a message to a session. Varp types it at the session's prompt when that is free.
    Say {
        /// The session's name, as `agent list` shows it.
        name: String,
        /// The message, on one line. Put more than a few sentences into a file and say where it is.
        text: String,
        /// Who it is from: the name of your own session. The message arrives as "[Varp, from NAME] ...".
        #[arg(long)]
        from: String,
        /// Try again for this many seconds while the session cannot take a message.
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },

    /// Make a session a project: Varp tells it to lead an area of work, to hand the parts to
    /// threads (agents of its own) and to come back only with what is done and what it needs.
    Lead {
        /// The session's name, as `agent list` shows it.
        name: String,
        /// End it: Varp tells the session to do its work itself again.
        #[arg(long)]
        stop: bool,
        /// Try again for this many seconds while the session cannot take a message.
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },

    /// Print what a session answered last.
    Read {
        /// The session's name, as `agent list` shows it.
        name: String,
    },

    /// List the threads of a session, the agents it started for itself: those at work, then those
    /// that are done.
    Threads {
        /// The session's name, as `agent list` shows it.
        name: String,
    },

    /// Print what one of a session's own agents answered last.
    Thread {
        /// The session's name, as `agent list` shows it.
        name: String,
        /// The agent's id, as `agent threads` shows it.
        id: String,
    },

    /// Print the plan a session wrote for you to look at.
    Plan {
        /// The session's name, as `agent list` shows it.
        name: String,
    },

    /// Open a tab for a session and run the command that starts it. The tab you are in stays in front.
    Start {
        /// The name of the session and of its tab.
        name: String,
        /// The command that starts or resumes it. `{name}` stands for the name.
        #[arg(long = "with")]
        with: String,
    },
}

/// How long Varp gets for one answer.
const ANSWERED_WITHIN: Duration = Duration::from_secs(30);
/// Between two tries of `say --wait`.
const AGAIN_AFTER: Duration = Duration::from_secs(3);
/// The longest name of a sender.
const FROM_MOST: usize = 40;

fn error(code: ErrorCode, message: impl Into<String>) -> ControlError {
    ControlError::new(code, message)
}

/// A connection to the Varp that runs here.
pub(super) struct Varp {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next: u64,
    /// Events that came while an answer was waited for.
    events: Vec<Value>,
}

/// The sockets Varp keeps for its phones, the newest first.
fn sockets() -> Vec<PathBuf> {
    let mut found: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(local_control::discovery_dir())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("remote-") && name.ends_with(".sock"))
        })
        .filter_map(|path| Some((std::fs::metadata(&path).ok()?.modified().ok()?, path)))
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.into_iter().map(|(_, path)| path).collect()
}

impl Varp {
    pub(super) fn connect() -> Result<Self, ControlError> {
        for path in sockets() {
            let Ok(stream) = UnixStream::connect(&path) else {
                continue;
            };
            let _ = stream.set_read_timeout(Some(ANSWERED_WITHIN));
            let _ = stream.set_write_timeout(Some(ANSWERED_WITHIN));
            let Ok(writer) = stream.try_clone() else {
                continue;
            };
            let mut varp = Self {
                reader: BufReader::new(stream),
                writer,
                next: 0,
                events: Vec::new(),
            };
            let hello = varp.call("hello", json!({}))?;
            if hello["protocol"] != 1 {
                return Err(error(
                    ErrorCode::ProtocolVersionUnsupported,
                    "this Varp speaks another protocol than this varpctrl",
                ));
            }
            return Ok(varp);
        }
        Err(error(
            ErrorCode::NoInstance,
            "Varp does not answer here: it is not running, Remote Control is off in its settings, \
             or it is a version from before `varpctrl agent`",
        ))
    }

    fn line(&mut self) -> Result<Value, ControlError> {
        let mut line = String::new();
        let read = self.reader.read_line(&mut line).map_err(|err| {
            error(
                ErrorCode::TransportUnavailable,
                format!("Varp did not answer: {err}"),
            )
        })?;
        if read == 0 {
            return Err(error(
                ErrorCode::TransportUnavailable,
                "Varp closed the connection",
            ));
        }
        serde_json::from_str(&line)
            .map_err(|err| error(ErrorCode::Internal, format!("not an answer of Varp: {err}")))
    }

    /// One request and its answer. An error of Varp's keeps its own code in `details`.
    pub(super) fn call(&mut self, op: &str, args: Value) -> Result<Value, ControlError> {
        self.next += 1;
        let id = self.next;
        let request = json!({ "id": id, "op": op, "args": args });
        writeln!(self.writer, "{request}").map_err(|err| {
            error(
                ErrorCode::TransportUnavailable,
                format!("Varp could not be asked: {err}"),
            )
        })?;
        loop {
            let mut message = self.line()?;
            if message.get("event").is_some() {
                self.events.push(message);
                continue;
            }
            if message["id"] != id {
                continue;
            }
            if message["ok"] == true {
                return Ok(message["data"].take());
            }
            let code = message["error"]["code"].as_str().unwrap_or("error");
            let said = message["error"]["message"].as_str().unwrap_or("it failed");
            return Err(ControlError::with_details(refusal(code), said, code));
        }
    }

    /// The next event of this name.
    fn event(&mut self, name: &str) -> Result<Value, ControlError> {
        let started = Instant::now();
        loop {
            if let Some(at) = self.events.iter().position(|event| event["event"] == name) {
                return Ok(self.events.remove(at));
            }
            if started.elapsed() > ANSWERED_WITHIN {
                return Err(error(
                    ErrorCode::TransportUnavailable,
                    "Varp did not say which sessions its tabs show",
                ));
            }
            let message = self.line()?;
            if message.get("event").is_some() {
                self.events.push(message);
            }
        }
    }
}

/// Varp's own word for what went wrong, as one of the codes this tool has.
fn refusal(code: &str) -> ErrorCode {
    match code {
        "bad_request" => ErrorCode::InvalidParams,
        "not_found" => ErrorCode::MissingTarget,
        "stale" => ErrorCode::StaleTarget,
        "busy" | "draft" | "pane_busy" | "pane_idle" | "unavailable" | "unreached" => {
            ErrorCode::TargetStateConflict
        }
        "unknown_op" | "unsupported" => ErrorCode::UnsupportedAction,
        _ => ErrorCode::Internal,
    }
}

/// Whether a refusal may be over a moment later: the session works on a page of its own, or
/// somebody is writing in it.
fn passes(refused: &ControlError) -> bool {
    matches!(
        refused.details.as_deref(),
        Some("busy" | "draft" | "unavailable" | "unreached")
    )
}

/// A session a tab shows.
#[derive(Debug, Clone, PartialEq)]
struct Shown {
    name: String,
    session: String,
    agent: String,
    /// `working`, `idle`, `waiting for an answer`, or empty when it is not known.
    doing: &'static str,
    helpers: u64,
    /// Since when it leads, in milliseconds since 1970, when it does.
    lead: Option<u64>,
    tab: String,
    pane: String,
    title: String,
    group: String,
    cwd: String,
}

impl Shown {
    fn told(&self) -> Value {
        json!({
            "name": self.name,
            "session": self.session,
            "agent": self.agent,
            "doing": self.doing,
            "agents_working": self.helpers,
            "lead": self.lead,
            "tab": self.tab,
            "pane": self.pane,
            "tab_title": self.title,
            "group": self.group,
            "cwd": self.cwd,
        })
    }
}

/// The sessions, from the answer of `state` and the event of `sessions`.
fn shown(state: &Value, sessions: &Value) -> Vec<Shown> {
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    // A tab's title and the name of its group.
    let mut tabs = std::collections::HashMap::new();
    for window in list(&state["windows"]) {
        let groups = list(&window["groups"]);
        for tab in list(&window["tabs"]) {
            let group = groups
                .iter()
                .find(|group| !tab["group"].is_null() && group["id"] == tab["group"])
                .map(|group| text(&group["name"]))
                .unwrap_or_default();
            let title = match tab["custom_title"].as_str() {
                Some(title) if !title.is_empty() => title.to_owned(),
                _ => text(&tab["title"]),
            };
            tabs.insert(text(&tab["id"]), (title, group));
        }
    }
    list(&sessions["data"]["sessions"])
        .iter()
        .map(|session| {
            let tab = text(&session["tab"]);
            let (title, group) = tabs.get(&tab).cloned().unwrap_or_default();
            let name = match text(&session["name"]) {
                name if name.is_empty() => title.clone(),
                name => name,
            };
            Shown {
                name,
                session: text(&session["session"]),
                agent: text(&session["agent"]),
                doing: match session["status"].as_str() {
                    Some("busy") => "working",
                    Some("idle") => "idle",
                    Some("waiting") => "waiting for an answer",
                    _ => "",
                },
                helpers: session["helpers"].as_u64().unwrap_or(0),
                lead: session["lead"].as_u64(),
                tab,
                pane: text(&session["pane"]),
                title,
                group,
                cwd: text(&session["cwd"]),
            }
        })
        .collect()
}

fn look(varp: &mut Varp) -> Result<Vec<Shown>, ControlError> {
    let state = varp.call("state", json!({}))?;
    varp.call("sessions", json!({}))?;
    let sessions = varp.event("sessions")?;
    Ok(shown(&state, &sessions))
}

/// The one session of that name. A name is taken as written first, then without regard to
/// capitals; two of the same name are not guessed between.
fn named<'a>(all: &'a [Shown], name: &str) -> Result<&'a Shown, ControlError> {
    let exact: Vec<&Shown> = all.iter().filter(|shown| shown.name == name).collect();
    let found = match exact.len() {
        0 => all
            .iter()
            .filter(|shown| shown.name.eq_ignore_ascii_case(name))
            .collect(),
        _ => exact,
    };
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err(error(
            ErrorCode::MissingTarget,
            format!(
                "no tab shows a session named {name}; `varpctrl agent list` says which there \
                 are, `varpctrl agent start` opens one"
            ),
        )),
        _ => Err(error(
            ErrorCode::AmbiguousTarget,
            format!("more than one tab shows a session named {name}"),
        )),
    }
}

/// The name of a sender as it stands in front of a message.
fn sender(from: &str) -> Result<String, ControlError> {
    let from = from.trim();
    let fine = !from.is_empty()
        && from.chars().count() <= FROM_MOST
        && from
            .chars()
            .all(|c| c.is_alphanumeric() || " -_.".contains(c));
    match fine {
        true => Ok(from.to_owned()),
        false => Err(error(
            ErrorCode::InvalidParams,
            format!(
                "--from: the name of your session, up to {FROM_MOST} letters, digits, spaces, \
                 - _ and ."
            ),
        )),
    }
}

/// A name for one message: sent again under it, it is typed once.
fn once() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("varpctrl-{}-{now}", std::process::id())
}

fn say(name: &str, text: &str, from: &str, wait: u64) -> Result<Value, ControlError> {
    let from = sender(from)?;
    let text = format!("[Varp, from {from}] {}", text.trim());
    ask(name, json!({ "do": "say", "text": text }), wait)
}

/// Asks a session for something that needs its prompt, again and again while that is not free.
fn ask(name: &str, what: Value, wait: u64) -> Result<Value, ControlError> {
    let mut varp = Varp::connect()?;
    let once = once();
    let started = Instant::now();
    loop {
        let all = look(&mut varp)?;
        let to = named(&all, name)?;
        let mut args = json!({
            "tab": to.tab,
            "pane": to.pane,
            "expect": to.session,
            "once": once,
        });
        for (key, value) in what.as_object().into_iter().flatten() {
            args[key] = value.clone();
        }
        match varp.call("agent.do", args) {
            Ok(answer) => {
                let mut sent = json!({ "sent": true, "to": to.name, "session": to.session });
                // What Varp says of it: since when a session leads, and whether that is new.
                for (key, value) in answer.as_object().into_iter().flatten() {
                    sent[key] = value.clone();
                }
                // It led already, or did not lead: nothing was said to it.
                if sent["new"] == false || sent["was"] == false {
                    sent["sent"] = json!(false);
                }
                return Ok(sent);
            }
            Err(refused) if passes(&refused) && started.elapsed() < Duration::from_secs(wait) => {
                std::thread::sleep(AGAIN_AFTER);
            }
            Err(refused) => return Err(refused),
        }
    }
}

/// What the agent wrote after the last message it was sent: its answer so far.
fn answer(items: &[Value]) -> (Option<String>, Vec<String>) {
    let asked = items.iter().rposition(|item| item["t"] == "user");
    let after = asked.map_or(0, |at| at + 1);
    let texts = items[after..]
        .iter()
        .filter(|item| item["t"] == "text")
        .filter_map(|item| item["text"].as_str().map(str::to_owned))
        .collect();
    let asked = asked.and_then(|at| items[at]["text"].as_str().map(str::to_owned));
    (asked, texts)
}

fn read(name: &str) -> Result<Value, ControlError> {
    let mut varp = Varp::connect()?;
    let all = look(&mut varp)?;
    let of = named(&all, name)?;
    let target = json!({ "tab": of.tab, "pane": of.pane });
    let opened = varp.call("chat.open", target.clone())?;
    let _ = varp.call("chat.close", target);
    let items = opened["items"].as_array().cloned().unwrap_or_default();
    let (asked, texts) = answer(&items);
    Ok(json!({
        "name": of.name,
        "session": of.session,
        "doing": of.doing,
        "agents_working": of.helpers,
        "lead": of.lead,
        "asked": asked,
        "answer": texts,
    }))
}

/// The session of that name and what Varp answers when it is asked `op` about it. `more`:
/// what the request says besides where the session is.
fn about(name: &str, op: &str, more: Value) -> Result<(Shown, Value), ControlError> {
    let mut varp = Varp::connect()?;
    let all = look(&mut varp)?;
    let of = named(&all, name)?;
    let mut args = json!({ "tab": of.tab, "pane": of.pane });
    for (key, value) in more.as_object().into_iter().flatten() {
        args[key] = value.clone();
    }
    let answer = varp.call(op, args)?;
    Ok((of.clone(), answer))
}

fn threads(name: &str) -> Result<Value, ControlError> {
    let (of, listed) = about(name, "agent.threads", json!({}))?;
    Ok(json!({
        "name": of.name,
        "session": of.session,
        "threads": listed["threads"].as_array().cloned().unwrap_or_default(),
    }))
}

fn thread(name: &str, id: &str) -> Result<Value, ControlError> {
    let (of, read) = about(name, "agent.thread", json!({ "id": id }))?;
    let items = read["items"].as_array().cloned().unwrap_or_default();
    let (asked, texts) = answer(&items);
    Ok(json!({
        "name": of.name,
        "session": of.session,
        "id": id,
        "state": read["state"],
        "asked": asked,
        "answer": texts,
    }))
}

fn plan(name: &str) -> Result<Value, ControlError> {
    let (of, plan) = about(name, "agent.plan", json!({}))?;
    let mut said = json!({ "name": of.name, "session": of.session });
    // Nothing more when the session has no plan.
    for key in ["path", "text", "changed", "cut"] {
        if let Some(value) = plan.get(key) {
            said[key] = value.clone();
        }
    }
    Ok(said)
}

/// A length of time in a few characters: `40s`, `12m`, `1h 05m`.
fn how_long(millis: u64) -> String {
    let seconds = millis / 1000;
    match seconds {
        0..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds % 3600 / 60),
    }
}

/// A line for each agent of a session's own: its id, whether it works, for how long it has
/// worked (or did, when it is done), and what it was asked to do. `now`: milliseconds since 1970.
fn thread_lines(threads: &[Value], now: u64) -> Vec<String> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let width = threads
        .iter()
        .map(|thread| text(&thread["id"]).chars().count())
        .max()
        .unwrap_or(0);
    threads
        .iter()
        .map(|thread| {
            let started = thread["started"].as_u64().unwrap_or(now);
            let until = match thread["state"].as_str() {
                Some("working") => now,
                _ => thread["updated"].as_u64().unwrap_or(started),
            };
            let line = format!(
                "{:width$}  {:7}  {:>7}  {}",
                text(&thread["id"]),
                text(&thread["state"]),
                how_long(until.saturating_sub(started)),
                text(&thread["title"]),
                width = width
            );
            line.trim_end().to_owned()
        })
        .collect()
}

fn start(name: &str, with: &str) -> Result<Value, ControlError> {
    let name = name.trim();
    let plain = |c: char| c.is_alphanumeric() || "-_.".contains(c);
    if name.is_empty() || name.chars().count() > 80 || !name.chars().all(plain) {
        return Err(error(
            ErrorCode::InvalidParams,
            "the name: letters, digits, - _ and . (it is put into the command)",
        ));
    }
    let command = with.replace("{name}", name);
    let mut varp = Varp::connect()?;
    let all = look(&mut varp)?;
    if all
        .iter()
        .any(|shown| shown.name.eq_ignore_ascii_case(name))
    {
        return Err(error(
            ErrorCode::TargetStateConflict,
            format!("a tab shows the session {name} already"),
        ));
    }
    let state = varp.call("state", json!({}))?;
    let opened = varp.call(
        "layout.open",
        json!({ "tabs": [{ "title": name, "command": command }], "into": "front" }),
    )?;
    // The tab that was in front of that window is put back in front: whoever sits there goes on.
    let front = state["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|window| window["id"] == opened["window"])
        .and_then(|window| window["tabs"].as_array())
        .into_iter()
        .flatten()
        .find(|tab| tab["active"] == true)
        .and_then(|tab| tab["id"].as_str());
    if let Some(front) = front {
        let _ = varp.call(
            "control",
            json!({
                "action": "tab.activate",
                "target": { "tab": { "type": "id", "id": front } },
                "params": { "mode": "target" },
            }),
        );
    }
    Ok(json!({ "started": name, "command": command, "tab": opened["tabs"][0] }))
}

/// What came of `lead` (or with `stop`, of ending it) for the session `name`, in a sentence.
/// `sent`: the answer of [`ask`].
fn lead_words(name: &str, stop: bool, sent: &Value) -> String {
    match (stop, sent["new"] == false, sent["was"] == false) {
        (false, true, _) => format!("{name} is a project already."),
        (false, false, _) => format!("{name} is a project now."),
        (true, _, true) => format!("{name} is not a project."),
        (true, _, false) => format!("{name} is no longer a project."),
    }
}

fn print_list(all: &[Shown]) {
    if all.is_empty() {
        println!("No tab shows an agent's session.");
        return;
    }
    for line in list_lines(all) {
        println!("{line}");
    }
}

/// A line for each session: its name, its agent, what it is doing, whether it leads and how many
/// agents of its own work, and the group of its tab.
fn list_lines(all: &[Shown]) -> Vec<String> {
    let width = all.iter().map(|shown| shown.name.chars().count()).max();
    let width = width.unwrap_or(0).max(4);
    let mut lines = Vec::new();
    for shown in all {
        let mut doing = match shown.doing {
            "" => "not known".to_owned(),
            doing => doing.to_owned(),
        };
        if shown.lead.is_some() {
            doing.push_str(", project");
        }
        if shown.helpers > 0 {
            let agents = if shown.helpers == 1 {
                "thread"
            } else {
                "threads"
            };
            doing.push_str(&format!(", {} {agents} working", shown.helpers));
        }
        let group = match shown.group.as_str() {
            "" => String::new(),
            group => format!("  [{group}]"),
        };
        lines.push(format!(
            "{:width$}  {:8}  {doing}{group}",
            shown.name,
            shown.agent,
            width = width
        ));
    }
    lines
}

fn print_answer(read: &Value) {
    let doing = read["doing"].as_str().unwrap_or_default();
    let name = read["name"].as_str().unwrap_or_default();
    match doing {
        "" => println!("{name}"),
        doing => println!("{name} ({doing})"),
    }
    let texts = read["answer"].as_array().cloned().unwrap_or_default();
    if texts.is_empty() {
        println!("No answer yet to what it was sent last.");
    }
    for text in texts {
        println!("\n{}", text.as_str().unwrap_or_default());
    }
}

pub(super) fn run_agent_command(
    command: AgentCommand,
    output_format: OutputFormat,
) -> Result<(), ControlError> {
    let pretty = matches!(output_format, OutputFormat::Pretty | OutputFormat::Text);
    let write = |value: &Value| match output_format {
        OutputFormat::Ndjson => write_json_line(value),
        _ => write_json(value),
    };
    match command {
        AgentCommand::List => {
            let all = look(&mut Varp::connect()?)?;
            if pretty {
                print_list(&all);
                return Ok(());
            }
            write(&Value::Array(all.iter().map(Shown::told).collect()))
        }
        AgentCommand::Say {
            name,
            text,
            from,
            wait,
        } => {
            let sent = say(&name, &text, &from, wait)?;
            if pretty {
                println!("Sent to {}.", sent["to"].as_str().unwrap_or(&name));
                return Ok(());
            }
            write(&sent)
        }
        AgentCommand::Lead { name, stop, wait } => {
            let what = match stop {
                true => "unlead",
                false => "lead",
            };
            let sent = ask(&name, json!({ "do": what }), wait)?;
            if pretty {
                let name = sent["to"].as_str().unwrap_or(&name);
                println!("{}", lead_words(name, stop, &sent));
                return Ok(());
            }
            write(&sent)
        }
        AgentCommand::Read { name } => {
            let read = read(&name)?;
            if pretty {
                print_answer(&read);
                return Ok(());
            }
            write(&read)
        }
        AgentCommand::Threads { name } => {
            let listed = threads(&name)?;
            if pretty {
                let threads = listed["threads"].as_array().cloned().unwrap_or_default();
                let now = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .map_or(0, |since| since.as_millis() as u64);
                if threads.is_empty() {
                    let name = listed["name"].as_str().unwrap_or(&name);
                    println!("{name} has no agents of its own to show.");
                }
                for line in thread_lines(&threads, now) {
                    println!("{line}");
                }
                return Ok(());
            }
            write(&listed)
        }
        AgentCommand::Thread { name, id } => {
            let read = thread(&name, &id)?;
            if pretty {
                let name = read["name"].as_str().unwrap_or(&name);
                print_answer(&json!({
                    "name": format!("{name}, agent {id}"),
                    "doing": read["state"],
                    "answer": read["answer"],
                }));
                return Ok(());
            }
            write(&read)
        }
        AgentCommand::Plan { name } => {
            let plan = plan(&name)?;
            if pretty {
                match plan["text"].as_str() {
                    Some(text) => {
                        println!("{}", text.trim_end());
                        if plan["cut"] == true {
                            let path = plan["path"].as_str().unwrap_or_default();
                            eprintln!("The plan is longer than this. All of it is in {path}");
                        }
                    }
                    None => {
                        let name = plan["name"].as_str().unwrap_or(&name);
                        println!("{name} has no plan to look at.");
                    }
                }
                return Ok(());
            }
            write(&plan)
        }
        AgentCommand::Start { name, with } => {
            let started = start(&name, &with)?;
            if pretty {
                println!("Opened a tab for {name}.");
                return Ok(());
            }
            write(&started)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Value {
        json!({ "windows": [{
            "id": "1",
            "groups": [{ "id": "g1", "name": "Garden" }],
            "tabs": [
                { "id": "10", "title": "zsh", "custom_title": "FERN", "group": "g1", "active": true },
                { "id": "11", "title": "claude", "custom_title": null, "group": null },
                { "id": "12", "title": "PINE", "group": "g1" },
            ],
        }]})
    }

    fn sessions() -> Value {
        json!({ "event": "sessions", "data": { "sessions": [
            { "tab": "10", "pane": "1", "name": "FERN", "session": "s-fern", "status": "busy",
              "agent": "claude", "helpers": 3, "cwd": "/home/a" },
            { "tab": "11", "pane": "2", "name": "", "session": "s-none", "status": "idle",
              "agent": "codex" },
            { "tab": "12", "pane": "3", "name": "Pine", "session": "s-pine", "status": "waiting",
              "agent": "claude", "lead": 1_800_000_000_000u64 },
        ]}})
    }

    #[test]
    fn the_sessions_with_their_tabs_and_groups() {
        let all = shown(&state(), &sessions());
        assert_eq!(all.len(), 3);
        assert_eq!(
            (
                all[0].name.as_str(),
                all[0].doing,
                all[0].helpers,
                all[0].group.as_str()
            ),
            ("FERN", "working", 3, "Garden")
        );
        // A session without a name goes by its tab.
        assert_eq!(
            (all[1].name.as_str(), all[1].group.as_str()),
            ("claude", "")
        );
        assert_eq!(all[2].doing, "waiting for an answer");
    }

    #[test]
    fn the_list_says_which_sessions_lead() {
        let all = shown(&state(), &sessions());
        assert_eq!(
            all.iter().map(|shown| shown.lead).collect::<Vec<_>>(),
            [None, None, Some(1_800_000_000_000)]
        );
        assert_eq!(
            list_lines(&all),
            [
                "FERN    claude    working, 3 threads working  [Garden]",
                "claude  codex     idle",
                "Pine    claude    waiting for an answer, project  [Garden]",
            ]
        );
        // And for a script: since when, or nothing.
        assert_eq!(all[0].told()["lead"], Value::Null);
        assert_eq!(all[2].told()["lead"], 1_800_000_000_000u64);
    }

    #[test]
    fn what_came_of_lead_in_a_sentence() {
        let new = json!({ "sent": true, "to": "FERN", "lead": 5, "new": true });
        let already = json!({ "sent": false, "to": "FERN", "lead": 5, "new": false });
        assert_eq!(lead_words("FERN", false, &new), "FERN is a project now.");
        assert_eq!(
            lead_words("FERN", false, &already),
            "FERN is a project already."
        );
        let ended = json!({ "sent": true, "to": "FERN", "was": true });
        let never = json!({ "sent": false, "to": "FERN", "was": false });
        assert_eq!(
            lead_words("FERN", true, &ended),
            "FERN is no longer a project."
        );
        assert_eq!(lead_words("FERN", true, &never), "FERN is not a project.");
        // A Varp that keeps no mark for this session (it runs on another computer) says
        // nothing of it: the words were said.
        let plain = json!({ "sent": true, "to": "FERN" });
        assert_eq!(lead_words("FERN", false, &plain), "FERN is a project now.");
        assert_eq!(
            lead_words("FERN", true, &plain),
            "FERN is no longer a project."
        );
    }

    #[test]
    fn a_session_is_found_by_its_name() {
        let mut all = shown(&state(), &sessions());
        assert_eq!(named(&all, "FERN").unwrap().session, "s-fern");
        // Without regard to capitals when nothing is written that way.
        assert_eq!(named(&all, "PINE").unwrap().session, "s-pine");
        assert_eq!(
            named(&all, "ASH").unwrap_err().code,
            ErrorCode::MissingTarget
        );
        all[1].name = "fern".to_owned();
        // As written wins; and two that only differ in capitals are not guessed between.
        assert_eq!(named(&all, "fern").unwrap().session, "s-none");
        assert_eq!(
            named(&all, "Fern").unwrap_err().code,
            ErrorCode::AmbiguousTarget
        );
    }

    #[test]
    fn the_answer_is_what_came_after_the_last_message() {
        let items = [
            json!({ "t": "user", "text": "first" }),
            json!({ "t": "text", "text": "old" }),
            json!({ "t": "user", "text": "[Varp, from FERN] status?" }),
            json!({ "t": "tool", "name": "Bash" }),
            json!({ "t": "text", "text": "Looking." }),
            json!({ "t": "text", "text": "All green." }),
        ];
        let (asked, texts) = answer(&items);
        assert_eq!(asked.as_deref(), Some("[Varp, from FERN] status?"));
        assert_eq!(texts, ["Looking.", "All green."]);
        assert_eq!(answer(&items[..3]).1, Vec::<String>::new());
    }

    #[test]
    fn the_agents_of_a_session_one_in_each_line() {
        assert_eq!(how_long(0), "0s");
        assert_eq!(how_long(59_999), "59s");
        assert_eq!(how_long(60_000), "1m");
        assert_eq!(how_long(59 * 60_000), "59m");
        assert_eq!(how_long(65 * 60_000), "1h 05m");
        let now = 1_800_000_000_000;
        let threads = [
            json!({ "id": "pine", "kind": "agent", "title": "Count the trees",
                "state": "working", "started": now - 12 * 60_000, "updated": now - 5_000 }),
            json!({ "id": "m1", "kind": "workflow", "run": "wf_maple", "title": "",
                "state": "done", "started": now - 3_600_000, "updated": now - 3_600_000 + 40_000 }),
        ];
        assert_eq!(
            thread_lines(&threads, now),
            [
                "pine  working      12m  Count the trees",
                "m1    done         40s",
            ]
        );
        assert!(thread_lines(&[], now).is_empty());
    }

    #[test]
    fn who_a_message_is_from() {
        assert_eq!(sender(" FERN ").unwrap(), "FERN");
        assert_eq!(sender("build-bot 2").unwrap(), "build-bot 2");
        for bad in ["", "a]b", "x\ny", &"n".repeat(FROM_MOST + 1)] {
            assert_eq!(sender(bad).unwrap_err().code, ErrorCode::InvalidParams);
        }
    }

    #[test]
    fn what_may_be_over_a_moment_later() {
        let refused = |code: &str| ControlError::with_details(refusal(code), "no", code);
        assert!(passes(&refused("busy")));
        assert!(passes(&refused("draft")));
        assert!(!passes(&refused("bad_request")));
        assert!(!passes(&refused("stale")));
        assert_eq!(refused("stale").code, ErrorCode::StaleTarget);
    }
}
