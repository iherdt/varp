//! Codex, as a [`Snapshot`].
//!
//! Everything comes from Codex's own server (`server`), which every Codex
//! terminal on this Mac is connected to: nothing is read off the screen, and
//! nothing is typed. What a client asks for goes to that server too, and the
//! terminal shows it like everything else.
//!
//! Nothing ties a terminal to its conversation except what it shows: Codex
//! writes the conversation's name into the title of its terminal. A new
//! conversation has no name yet; it counts when it is the only one that began
//! in that folder since that Codex was started. When neither holds, the pane
//! stays a terminal for the client. The server keeps conversations whose
//! terminal is closed, so being the only one in the folder is not enough: a
//! message would go where nobody sees it.
//!
//! Not seen: a Codex without that server (`--no-daemon`), and one on another
//! machine.

mod ask;
mod chat;
mod items;
pub(in super::super) mod server;
mod state;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

pub(in super::super) use self::chat::{Past, open as open_chat};
pub(in super::super) use self::items::label;
use self::server::{Joined, Server};
use self::state::{State as Said, Thread, Usage};
use super::super::OpError;
use super::super::keeper::{self, Look, Place, Seen};
use super::super::sessions;
use super::screen::{Screen, Task, stale};
use super::{
    Choice, Choices, Doing, FORMAT_VERSION, Kind, Meter, Model, Session, Snapshot, Source, State,
};

/// A conversation that cannot be joined yet is tried again after this.
const JOIN_AGAIN: Duration = Duration::from_secs(1);

/// How long the server gets to show that it did what it was asked.
const DONE_WITHIN: Duration = Duration::from_secs(5);

/// A process starts a moment before its conversation, by clocks that differ
/// in how exact they are.
const SAME_START: u64 = 2_000;

/// Codex counts how full its context is without what it always holds
/// (`BASELINE_TOKENS` in its source).
const BASELINE: u64 = 12_000;

/// A Codex in a pane.
#[derive(Debug, Clone, PartialEq)]
pub(in super::super) struct Running {
    pub pid: u32,
    /// The folder it was started in.
    pub cwd: String,
    /// When it was started, in milliseconds since 1970.
    pub started: u64,
    /// The title of its terminal.
    pub title: String,
}

/// The Codex a person types into, the outermost. One that another agent runs is that agent's
/// business.
fn in_place(place: &Place, look: &Look) -> Option<u32> {
    let pid = look.program_in(place, |pid| look.is_program(pid, &["codex"]))?;
    (!look.is_of(pid, &["claude"], place)).then_some(pid)
}

/// The Codex in what a pane with this shell shows, and the title of its terminal.
fn process(look: &Look, shell: u32, seen: &Seen) -> Option<(u32, String)> {
    let any = look
        .processes
        .keys()
        .any(|pid| look.is_program(*pid, &["codex"]));
    if !any {
        return None;
    }
    let (pid, way) = look.find(shell, seen, |place| in_place(place, look), |_| false)?;
    let title = keeper::title_on(&way).unwrap_or(&seen.title);
    Some((pid, title.to_owned()))
}

/// Looks for a Codex in a pane. Not for the app's own thread.
pub(in super::super) fn running(look: &Look, shell: Option<u32>, seen: &Seen) -> Option<Running> {
    let (pid, title) = process(look, shell?, seen)?;
    let (cwd, started) = sessions::folder_and_start(pid)?;
    Some(Running {
        pid,
        cwd,
        started,
        title,
    })
}

/// How sure it is that a terminal shows a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum By {
    /// The terminal says its name.
    Name,
    /// It is the only new one in that folder.
    Folder,
}

/// Whether a title like `⠇ Fix the login | shop` names this conversation.
/// Long names are cut off there.
fn says(title: &str, name: &str) -> bool {
    let name = name.trim();
    let mut parts = title.split(" | ").map(|part| {
        // What turns while it works stands in front.
        match part.split_once(' ') {
            Some((sign, rest)) if sign.chars().all(|c| ('\u{2800}'..='\u{28ff}').contains(&c)) => {
                rest.trim()
            }
            _ => part.trim(),
        }
    });
    !name.is_empty()
        && (title.trim() == name
            || parts.any(|part| {
                let cut = part
                    .strip_suffix("...")
                    .or_else(|| part.strip_suffix('\u{2026}'));
                part == name
                    || cut.is_some_and(|start| {
                        start.trim_end().chars().count() >= 8 && name.starts_with(start.trim_end())
                    })
            }))
}

/// `/tmp` is `/private/tmp`, and the server says the latter.
fn same_folder(one: &str, other: &str) -> bool {
    let plain = |path: &str| {
        let path = path.strip_prefix("/private").unwrap_or(path);
        path.trim_end_matches('/').to_owned()
    };
    !one.is_empty() && plain(one) == plain(other)
}

/// The conversation that terminal shows.
fn shown<'a>(
    threads: impl Iterator<Item = &'a Thread>,
    running: &Running,
) -> Option<(&'a Thread, By)> {
    let threads: Vec<&Thread> = threads.collect();
    let one = |found: Vec<&'a Thread>, by| match found.as_slice() {
        [only] => Some((*only, by)),
        _ => None,
    };
    let named: Vec<&Thread> = threads
        .iter()
        .copied()
        .filter(|thread| {
            thread
                .name
                .as_deref()
                .is_some_and(|name| says(&running.title, name))
        })
        .collect();
    if !named.is_empty() {
        let here = named
            .iter()
            .copied()
            .filter(|thread| same_folder(&thread.cwd, &running.cwd))
            .collect();
        return one(here, By::Name).or_else(|| one(named, By::Name));
    }
    let new = threads
        .into_iter()
        .filter(|thread| {
            thread.name.is_none()
                && same_folder(&thread.cwd, &running.cwd)
                && thread.begun + SAME_START >= running.started
        })
        .collect();
    one(new, By::Folder)
}

/// A Codex in a pane, and its conversation as far as it is known.
pub(super) struct Found {
    running: Running,
    server: Arc<Server>,
    thread: Option<(String, By)>,
    joined: Option<Joined>,
    tried: Option<Instant>,
    /// The program its process was when it was found: with it the process is known again
    /// where the time it began is not exact (`sessions::still_runs`).
    program: Option<String>,
}

pub(super) async fn find(running: Running) -> Option<Found> {
    let server = server::connect().await?;
    let thread = shown(server.state().shown(), &running).map(|(t, by)| (t.id.clone(), by));
    // Only where it is needed to know the process again.
    let program = match sessions::START_IS_KEPT {
        true => None,
        false => sessions::program(running.pid),
    };
    Some(Found {
        running,
        server,
        thread,
        joined: None,
        tried: None,
        program,
    })
}

/// What was found before, brought up to date with a new look at the pane.
pub(super) fn carried_on(before: Found, now: Found) -> Found {
    let same = before.running.pid == now.running.pid && Arc::ptr_eq(&before.server, &now.server);
    match (&before.thread, &now.thread) {
        (Some((was, _)), Some((is, _))) if same && was == is => Found {
            running: now.running,
            thread: now.thread,
            ..before
        },
        // A name that the title does not say yet, for a moment.
        (Some((was, By::Folder)), None)
            if same && now.server.state().get(was).is_some_and(|t| t.loaded) =>
        {
            Found {
                running: now.running,
                ..before
            }
        }
        _ => now,
    }
}

impl Found {
    /// The connection ended: the server was started again, most likely, or the line broke for a
    /// moment. A reason to connect again, and no sign that Codex has ended (see `has_ended`).
    pub(super) fn is_gone(&self) -> bool {
        !self.server.is_open()
    }

    /// Its process has ended: the one sure sign that this Codex is gone. The process says it, by
    /// its number and when it was started; the connection to the server does not.
    pub(super) fn has_ended(&self) -> bool {
        !sessions::still_runs(
            self.running.pid,
            self.running.started,
            self.program.as_deref(),
        )
    }

    pub(super) fn session(&self) -> Option<&str> {
        self.thread.as_ref().map(|(thread, _)| thread.as_str())
    }

    /// Its process.
    pub(super) fn pid(&self) -> u32 {
        self.running.pid
    }

    async fn join(&mut self) {
        let Some((thread, _)) = &self.thread else {
            return;
        };
        if self.joined.is_some() || self.tried.is_some_and(|at| at.elapsed() < JOIN_AGAIN) {
            return;
        }
        self.joined = self.server.join(thread).await;
        self.tried = Some(Instant::now());
    }

    pub(super) async fn snapshot(&mut self) -> Option<Snapshot> {
        self.join().await;
        let (thread, by) = self.thread.as_ref()?;
        let said = self.server.state();
        Some(snapshot(&said, said.get(thread)?, *by))
    }

    /// `agent.do`.
    pub(super) async fn run(&mut self, task: Task) -> Result<(), OpError> {
        self.join().await;
        let (thread, by) = self
            .thread
            .clone()
            .ok_or_else(|| OpError::not_found("the conversation in this pane is not known"))?;
        match task {
            Task::Answer { question, choice } => self.answer(&thread, &question, choice).await,
            Task::Interrupt => {
                let turn = self.said(&thread, |thread| thread.turn.clone());
                // Nothing under way: it is stopped already.
                let Some(turn) = turn.flatten() else {
                    return Ok(());
                };
                let params = json!({ "threadId": thread, "turnId": turn });
                self.server.call("turn/interrupt", params).await.map(drop)
            }
            Task::Model(id) => {
                let effort = {
                    let said = self.server.state();
                    let effort = said.get(&thread).and_then(|thread| thread.effort.clone());
                    let model = said
                        .known_models()
                        .iter()
                        .find(|model| model.id == id)
                        .ok_or_else(|| {
                            OpError::bad_request(format!("{id:?} is not a model of Codex"))
                        })?;
                    // An effort the other model does not have would be refused.
                    effort
                        .filter(|effort| !model.efforts.contains(effort))
                        .and(model.default_effort.clone())
                };
                let mut params = json!({ "threadId": thread, "model": id });
                if let Some(effort) = effort {
                    params["effort"] = json!(effort);
                }
                self.server
                    .call("thread/settings/update", params)
                    .await
                    .map(drop)
            }
            Task::Effort(id) => {
                let params = json!({ "threadId": thread, "effort": id });
                self.server
                    .call("thread/settings/update", params)
                    .await
                    .map(drop)
            }
            Task::Say(text) => {
                if by != By::Name {
                    return Err(OpError::new(
                        "unavailable",
                        "this conversation has no name yet: type into its terminal",
                    ));
                }
                let input = json!([{ "type": "text", "text": text }]);
                let params = json!({ "threadId": thread, "input": input });
                self.server.call("turn/start", params).await.map(drop)
            }
            Task::Restart { .. } => Err(OpError::new(
                "unsupported",
                "Codex cannot be started again from here",
            )),
            Task::Connectors
            | Task::MenuPick { .. }
            | Task::MenuPage { .. }
            | Task::MenuBack { .. }
            | Task::MenuLeave
            | Task::Rewind { .. } => Err(OpError::bad_request("Codex cannot be asked for that")),
        }
    }

    fn said<T>(&self, thread: &str, look: impl FnOnce(&Thread) -> T) -> Option<T> {
        self.server.state().get(thread).map(look)
    }

    async fn answer(&self, thread: &str, question: &str, choice: u32) -> Result<(), OpError> {
        let asked = self
            .until(Duration::from_secs(1), || {
                self.server.state().question(thread, question).cloned()
            })
            .await
            .ok_or_else(stale)?;
        let reply = asked
            .reply(choice)
            .ok_or_else(|| OpError::bad_request(format!("choice: {choice} is not offered")))?;
        match reply {
            ask::Reply::More(left) => {
                if let Some(thread) = self.server.state().get_mut(thread)
                    && let Some(asked) = thread
                        .asked
                        .iter_mut()
                        .find(|asked| asked.request == left.request)
                {
                    *asked = left;
                }
                Ok(())
            }
            ask::Reply::Send(result) => {
                self.server.answer(&asked.request, result);
                self.until(DONE_WITHIN, || {
                    let open = self.said(thread, |thread| {
                        thread.asked.iter().any(|a| a.request == asked.request)
                    });
                    (open != Some(true)).then_some(())
                })
                .await
                .ok_or_else(|| OpError::new("unavailable", "Codex did not take the answer"))
            }
        }
    }

    /// Looks until there is something to see.
    async fn until<T>(&self, within: Duration, look: impl Fn() -> Option<T>) -> Option<T> {
        let start = Instant::now();
        loop {
            if let Some(found) = look() {
                return Some(found);
            }
            if start.elapsed() > within || self.is_gone() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// How full the context is, as Codex itself counts it.
fn full(usage: &Usage) -> Option<(u8, u64)> {
    let window = usage.window.filter(|window| *window > BASELINE)?;
    let room = window - BASELINE;
    let left = room.saturating_sub(usage.tokens.saturating_sub(BASELINE));
    let left = (left as f64 / room as f64 * 100.).round() as u8;
    Some((100 - left.min(100), window))
}

/// A limit's window by its length.
fn window_name(minutes: u64) -> (String, String) {
    match minutes {
        300 => ("five_hour".to_owned(), "5 hours".to_owned()),
        10_080 => ("week".to_owned(), "7 days".to_owned()),
        minutes if minutes % 1440 == 0 => {
            let days = minutes / 1440;
            let plural = if days == 1 { "day" } else { "days" };
            (format!("limit:{minutes}"), format!("{days} {plural}"))
        }
        minutes => {
            let hours = minutes.div_ceil(60);
            let plural = if hours == 1 { "hour" } else { "hours" };
            (format!("limit:{minutes}"), format!("{hours} {plural}"))
        }
    }
}

fn meters(said: &Said, thread: &Thread) -> Vec<Meter> {
    let mut meters = Vec::new();
    if let Some(usage) = &thread.usage
        && let Some((percent, window)) = full(usage)
    {
        meters.push(Meter {
            id: "context".to_owned(),
            label: "Context".to_owned(),
            percent,
            used: Some(usage.tokens),
            size: Some(window),
            resets_at: None,
            source: Source::Reported,
            at: usage.at,
        });
    }
    let Some((limits, at)) = said.known_limits() else {
        return meters;
    };
    for window in ["primary", "secondary"] {
        let window = &limits[window];
        let (Some(percent), Some(minutes)) = (
            window["usedPercent"].as_f64(),
            window["windowDurationMins"].as_u64(),
        ) else {
            continue;
        };
        let resets_at = window["resetsAt"].as_u64().map(|at| at * 1000);
        // It has started over since: what is used now is not known.
        if resets_at.is_some_and(|resets_at| resets_at <= super::now()) {
            continue;
        }
        let (id, label) = window_name(minutes);
        meters.push(Meter {
            id,
            label,
            percent: percent.round().clamp(0., 100.) as u8,
            used: None,
            size: None,
            resets_at,
            source: Source::Reported,
            at: *at,
        });
    }
    meters
}

/// An effort in words.
fn effort_name(id: &str) -> String {
    match id {
        "xhigh" => "Extra high".to_owned(),
        id => {
            let mut letters = id.chars();
            letters
                .next()
                .map(|first| first.to_uppercase().chain(letters).collect())
                .unwrap_or_default()
        }
    }
}

fn snapshot(said: &Said, thread: &Thread, by: By) -> Snapshot {
    let model = thread.model.as_deref().map(|id| Model {
        id: id.to_owned(),
        name: said
            .known_models()
            .iter()
            .find(|model| model.id == id)
            .map_or_else(|| id.to_owned(), |model| model.name.clone()),
    });
    let choice = |id: &str, name: &str| Choice {
        id: id.to_owned().into(),
        name: name.to_owned().into(),
    };
    let choices = Choices {
        models: said
            .known_models()
            .iter()
            .filter(|known| !known.hidden || Some(&known.id) == thread.model.as_ref())
            .map(|known| choice(&known.id, &known.name))
            .collect(),
        efforts: said
            .known_models()
            .iter()
            .find(|known| Some(&known.id) == thread.model.as_ref())
            .map(|known| &known.efforts)
            .into_iter()
            .flatten()
            .map(|id| choice(id, &effort_name(id)))
            .collect(),
    };
    let mut can = vec!["message", "interrupt", "commands"];
    if by == By::Name {
        can.push("say");
    }
    if !choices.models.is_empty() {
        can.push("model");
    }
    if !choices.efforts.is_empty() {
        can.push("effort");
    }
    let doing = thread.doing();
    Snapshot {
        v: FORMAT_VERSION,
        agent: Kind {
            id: "codex".into(),
            name: "Codex".into(),
        },
        session: Session {
            id: thread.id.clone(),
            name: thread.name.clone().unwrap_or_default(),
            cwd: thread.cwd.clone(),
            far: false,
            run: None,
        },
        state: doing.map(|is| State {
            is,
            since: thread.since,
        }),
        model,
        effort: thread.effort.clone(),
        tokens: thread.usage.map(|usage| usage.tokens),
        meters: meters(said, thread),
        unseen: None,
        helpers: None,
        screen: Some(Screen {
            ready: doing != Some(Doing::Asking),
            activity: thread.activity(),
            question: thread
                .asked
                .iter()
                .find_map(|asked| ask::question(thread, asked)),
            menu: None,
        }),
        can,
        choices,
    }
}

/// A conversation in the words of the tab list.
pub(in super::super) struct Listed {
    pub agent: Kind,
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub status: &'static str,
    pub updated: u64,
    /// It can be started again from a client.
    pub restarts: bool,
    /// How many agents of its own it has at work, when it says so.
    pub helpers: Option<u32>,
}

/// The conversations those terminals show, for the tab list.
pub(in super::super) async fn listed(all: Vec<Running>) -> Vec<Option<Listed>> {
    let server = match all.is_empty() {
        true => None,
        false => server::connect().await,
    };
    let Some(server) = server else {
        return all.iter().map(|_| None).collect();
    };
    let said = server.state();
    all.iter()
        .map(|running| {
            let (thread, _) = shown(said.shown(), running)?;
            Some(Listed {
                agent: Kind {
                    id: "codex".into(),
                    name: "Codex".into(),
                },
                id: thread.id.clone(),
                name: thread.name.clone().unwrap_or_default(),
                cwd: thread.cwd.clone(),
                status: match thread.doing() {
                    Some(Doing::Working) => "busy",
                    Some(Doing::Asking) => "waiting",
                    Some(Doing::Idle) => "idle",
                    None => "",
                },
                updated: thread.since.or(thread.updated).unwrap_or_default(),
                helpers: None,
                restarts: false,
            })
        })
        .collect()
}

/// The conversation in a pane, for `chat.open`.
pub(in super::super) async fn conversation(running: Running) -> Option<String> {
    let found = find(running).await?;
    found.thread.map(|(id, _)| id)
}

fn data(answer: &Value) -> &[Value] {
    answer["data"].as_array().map(Vec::as_slice).unwrap_or(&[])
}
