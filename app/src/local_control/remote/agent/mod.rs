//! What a coding agent in a pane says about itself, in one format for every
//! agent.
//!
//! A remote client draws an agent's tab: its name, what it is doing, its
//! model, how full its context is, how much of the account's limits is used,
//! and the buttons that make sense for it. None of that may depend on which
//! agent it is, or on a status line somebody set up. So this app is the only
//! place that knows agents: an adapter per agent (`claude`, `codex`) reads what that
//! agent itself records and answers with a [`Snapshot`]. Any other agent can
//! report itself, in an open format (`live`).
//!
//! Two rules hold for every adapter:
//!
//! - What is not known is left out. No number is worked out from a guess: a
//!   context percentage is given only when the agent reported one, because
//!   the size it counts against depends on settings nobody else sees.
//! - Every number says where it comes from (`source`) and from when it is
//!   (`at`, milliseconds since 1970), so that a client can show its age.
//!
//! `agent.open` answers with the snapshot of the agent in a pane (`null` when
//! there is none) and sends it again, whole, as an `agent` event whenever it
//! changes, until `agent.close` or the end of the connection. `agent.addon`
//! is about the optional helper that lets an agent report more; see `addon`.
//! `agent.do` asks the agent for something; see `screen`.
//!
//! Two things are read on request and not followed. `agent.threads` lists what the agents do
//! that a session started for itself, and `agent.thread` gives the conversation of one of
//! them (`claude::threads`). `agent.plan` gives the plan a session wrote for its person to look
//! at (`plan`).
//!
//! Which sessions were told to lead is remembered (`leads`): the list of sessions says it, and
//! `agent.do` with `unlead` ends it.

pub(super) mod addon;
mod claude;
pub(super) mod codex;
mod leads;
pub(super) mod live;
pub(super) mod many;
mod opencode;
mod plan;
pub(crate) mod reports;
mod screen;
pub(super) mod which;

use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{OnceCell, mpsc};

pub(super) use self::claude::{helpers_here, plan_here};
pub(super) use self::leads::since as lead_since;
use self::screen::Pane;
pub(super) use self::screen::{LEAD, UNLEAD};
use super::keeper::Look;
use super::ops::{self, PaneRef, TypedOnce};
use super::{BridgeSpawner, OpError, OpResult, chat, mirror, state, whole};

/// Version of [`Snapshot`]. New fields may come without a new version;
/// a client leaves out what it does not know.
const FORMAT_VERSION: u32 = 1;

/// How often the screen of a followed agent is looked at.
const LOOK_INTERVAL: Duration = Duration::from_millis(250);

/// Every how many looks its files are read too.
const READ_EVERY: u32 = 4;

/// Every how many looks the pane is searched again for the session in it: it
/// may have ended, or another one may have been started.
const FIND_EVERY: u32 = 16;

/// An agent as a client sees it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Snapshot {
    /// [`FORMAT_VERSION`].
    pub v: u32,
    pub agent: Kind,
    pub session: Session,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<State>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<Model>,
    /// In the agent's own word, as in `choices.efforts`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Tokens the conversation held at the last answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    /// The levels worth a ring, the most important first.
    pub meters: Vec<Meter>,
    /// What it shows right now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen: Option<screen::Screen>,
    /// For a session of another machine that its machine has not confirmed for three minutes or
    /// more: for how many seconds, in whole minutes. Not known is not gone, so the session
    /// stays; `state` is left out then, since nobody knows what it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unseen: Option<u64>,
    /// How many agents of its own it has at work right now, when that is known and at least
    /// one. A client shows the number and nothing of them: they come and go.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helpers: Option<u32>,
    /// What a client can do with this agent.
    pub can: Vec<&'static str>,
    pub choices: Choices,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Kind {
    pub id: Cow<'static, str>,
    pub name: Cow<'static, str>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Session {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cwd: String,
    /// It runs on the machine the pane is connected to, not on this Mac.
    pub far: bool,
    /// Another number each time it is started: what holds "for this session
    /// only" ends with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct State {
    pub is: Doing,
    /// Since when, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub since: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Doing {
    Working,
    Idle,
    /// It waits for an answer before it goes on.
    Asking,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Model {
    pub id: String,
    pub name: String,
}

/// How much of something is used.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Meter {
    /// `context`, or a limit of the account: `five_hour`, `week`, and
    /// `week:<model>` for one model's share.
    pub id: String,
    pub label: String,
    /// 0 to 100.
    pub percent: u8,
    /// In tokens, for the context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// When a limit starts over.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
    pub source: Source,
    pub at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Source {
    /// The agent handed it over itself (the add-on).
    Reported,
    /// Read from what the agent keeps for itself.
    Saved,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub(super) struct Choices {
    pub models: Vec<Choice>,
    pub efforts: Vec<Choice>,
}

/// Something that can be picked: `id` is what the agent is told.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Choice {
    pub id: Cow<'static, str>,
    pub name: Cow<'static, str>,
}

pub(super) fn now() -> u64 {
    millis(SystemTime::now())
}

pub(super) fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or_default()
}

/// The key of the subscription for a pane.
pub(super) fn key(args: &Value) -> Result<(PaneRef, String), OpError> {
    let pane = PaneRef::from_args(args)?;
    let key = format!("agent:{}", pane.key());
    Ok((pane, key))
}

/// `agent.open`.
pub(super) async fn open(
    pane: PaneRef,
    key: String,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>), OpError> {
    // A computer that is busy just now is asked again before that is the answer.
    let mut tries = 0;
    let found = loop {
        match find(&pane, &spawner).await {
            Err(err) if err.code == UNSEEN && tries < MISSES => {
                tries += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            found => break found?,
        }
    };
    let (found, mut snapshot) = look(found).await;
    let (rows, cols) = InPane::new(&pane, &spawner).look().await?;
    if let Some(snapshot) = &mut snapshot {
        found_seen(&found, snapshot, &rows, cols);
    }
    let answer = json!({ "sub": key, "agent": snapshot });
    let task = tokio::spawn(follow(pane, key, found, snapshot, spawner, out_tx));
    Ok((answer, task))
}

/// The agent in a pane, by its adapter.
enum InTab {
    Claude(Box<claude::Found>),
    Codex(Box<codex::Found>),
    Live(Box<live::Report>),
}

/// The session in the pane, as far as it is known.
type Found = Option<InTab>;

impl InTab {
    /// For the log.
    fn name(&self) -> String {
        match self {
            InTab::Claude(_) => "claude".to_owned(),
            InTab::Codex(_) => "codex".to_owned(),
            InTab::Live(report) => report.snapshot().agent.id.into_owned(),
        }
    }

    /// Whether its process has ended: the one sure sign that it is gone, whatever a look at the pane finds.
    /// Nothing else says so: not a connection to the agent that closed, not a report that cannot be
    /// read just now.
    fn has_ended(&self) -> bool {
        match self {
            InTab::Claude(found) => found.has_ended(),
            InTab::Codex(found) => found.has_ended(),
            InTab::Live(report) => report.has_ended(),
        }
    }

    /// Its process on this computer. `None` for a session of another machine.
    fn pid_here(&self) -> Option<u32> {
        match self {
            InTab::Claude(found) => found.pid_here(),
            InTab::Codex(found) => Some(found.pid()),
            InTab::Live(report) => Some(report.pid()),
        }
    }

    /// A session of another machine that the pane showed before and that nothing on the screen
    /// names now (`which::FarSession::named`).
    fn is_kept_only(&self) -> bool {
        matches!(self, InTab::Claude(found) if found.is_kept_only())
    }

    /// The file of the plan its session wrote for its person to look at, if it keeps one in a
    /// file on this computer; whether there is a plan just now, the file says (`plan`). Each
    /// agent has a place of its own for it.
    fn plan_file(&self) -> Option<PathBuf> {
        match self {
            InTab::Claude(found) => found.plan_file(),
            // Neither keeps a plan where it can be read.
            InTab::Codex(_) | InTab::Live(_) => None,
        }
    }
}

/// The longest id that is taken for a part of a file's name.
const ID_MOST: usize = 80;

/// Whether an id can stand as a part of a file's name and nothing else: letters, digits, `-`
/// and `_`. An id comes from a client or out of a file; no path is made from one that is not
/// plain.
fn plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= ID_MOST
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// What is read about the agent in a pane on request.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// `agent.threads`.
    Threads,
    /// `agent.thread`: the agent `id`, and with `before` the part of its conversation that ends
    /// at that place.
    Thread { id: String, before: Option<u64> },
    /// `agent.plan`.
    Plan,
}

impl Wanted {
    fn from_args(op: &str, args: &Value) -> Result<Self, OpError> {
        match op {
            "agent.threads" => Ok(Self::Threads),
            "agent.plan" => Ok(Self::Plan),
            _ => {
                let id = args.get("id").and_then(Value::as_str).unwrap_or_default();
                if !plain(id) {
                    return Err(OpError::bad_request(
                        "id: the id of an agent, of letters, digits, - and _",
                    ));
                }
                let before = match args.get("before") {
                    None | Some(Value::Null) => None,
                    Some(place) => Some(place.as_u64().ok_or_else(|| {
                        OpError::bad_request("before: the place an answer gave as earlier")
                    })?),
                };
                Ok(Self::Thread {
                    id: id.to_owned(),
                    before,
                })
            }
        }
    }
}

/// `agent.threads`, `agent.thread` and `agent.plan`: what the agents of the session in a pane
/// do, the conversation of one of them, and the plan the session wrote. All three only read.
/// Only Claude Code on this computer keeps such things where they can be read: any other agent,
/// and a session of another machine, has no threads and no plan.
pub(super) async fn read_op(op: &str, args: &Value, spawner: BridgeSpawner) -> OpResult {
    let (pane, _) = key(args)?;
    // Before the pane is looked at: an id that is no name is never looked for.
    let wanted = Wanted::from_args(op, args)?;
    let found = find(&pane, &spawner).await?;
    let plan = found.as_ref().and_then(InTab::plan_file);
    let claude = match found {
        Some(InTab::Claude(found)) if !found.is_far() => Some(found),
        _ => None,
    };
    tokio::task::spawn_blocking(move || match wanted {
        Wanted::Plan => Ok(plan::read(plan.as_deref())),
        Wanted::Threads => {
            let threads = claude.map(|found| found.threads()).unwrap_or_default();
            Ok(json!({ "threads": threads }))
        }
        Wanted::Thread { id, before } => match claude {
            Some(found) => found.thread(&id, before),
            None => Err(OpError::not_found("this session has no agent with that id")),
        },
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the agent's files could not be read"))?
}

/// A look at the pane that found an agent, or none, or could not tell.
enum Looked {
    Here(which::Runs),
    Far(Box<claude::Found>),
    Nothing,
}

/// The code of an answer that says nothing about the pane: the computer is busy.
const UNSEEN: &str = "unavailable";

/// What a look at the pane came to.
enum Sought {
    Found(InTab),
    /// No agent is in the pane.
    Nothing,
    /// The process of an agent runs in the pane (this one), but the agent cannot be asked just
    /// now: its server does not answer. That says nothing about that agent, and it says that no
    /// other agent is in the pane.
    Unread(u32),
}

impl Sought {
    /// `kept` is the process of the agent that was found before, when it runs on this computer.
    fn now(&self, kept: Option<u32>) -> Now {
        match self {
            Sought::Found(_) => Now::Agent,
            Sought::Nothing => Now::Nothing,
            Sought::Unread(pid) => Now::Unread {
                same: kept == Some(*pid),
            },
        }
    }

    fn found(self) -> Found {
        match self {
            Sought::Found(found) => Some(found),
            Sought::Nothing | Sought::Unread(_) => None,
        }
    }
}

/// [`Sought`], without what was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    Agent,
    Nothing,
    /// An agent that cannot be asked just now. `same`: it is the process of the agent that was
    /// found before.
    Unread {
        same: bool,
    },
}

/// What a new look at the pane means for the agent that was found before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Means {
    /// What was found before stands.
    Stays,
    /// It stands, and this was one more look in a row that found nothing.
    Missed,
    /// What the look found is in the pane now: an agent, or none.
    Changed,
}

/// Not known is not gone. `was` is `None` when no agent was found before, and otherwise says
/// whether the process of that agent has ended; `misses` counts the looks in a row that found
/// nothing. A look in between the regular ones (`regular` is false; made because the agent itself
/// went quiet) does not count as one of them: three of those pass in a moment.
fn means(was: Option<bool>, now: Now, misses: u32, regular: bool) -> Means {
    match (now, was) {
        (Now::Agent, _) => Means::Changed,
        // Its process runs, the pane shows nothing of it: a record that is being written, a tmux
        // that is slow. Only after some looks in a row is it gone from the pane.
        (Now::Nothing, Some(false)) if misses < MISSES => {
            if regular {
                Means::Missed
            } else {
                Means::Stays
            }
        }
        (Now::Nothing, _) => Means::Changed,
        // Another process than the agent before: the pane shows something else now (a tmux
        // went to another window), and what it shows cannot be asked yet. The agent before is
        // not in the pane any more.
        (Now::Unread { same: false }, _) => Means::Changed,
        // The agent before has ended, and what is there now cannot be asked yet.
        (Now::Unread { same: true }, Some(true)) => Means::Changed,
        (Now::Unread { same: true }, _) => Means::Stays,
    }
}

/// The agent in the pane, for a first look: one that cannot be asked just now is none yet.
async fn find(pane: &PaneRef, spawner: &BridgeSpawner) -> Result<Found, OpError> {
    seek(pane, spawner).await.map(Sought::found)
}

async fn seek(pane: &PaneRef, spawner: &BridgeSpawner) -> Result<Sought, OpError> {
    let seen = chat::seen(pane, spawner).await?;
    let runs = tokio::task::spawn_blocking(move || {
        let look = Look::here()?;
        let on_screen = seen.on_screen();
        let reports = dirs::home_dir()
            .map(|home| live::reports(&home, &look.processes))
            .unwrap_or_default();
        if let Some(runs) = which::runs_here(&look, seen.shell, &on_screen, &reports) {
            return Some(Looked::Here(runs));
        }
        // What does not answer (the other machine, a tmux) is not the same as nothing there.
        match claude::find_far(&look, seen.shell, &on_screen) {
            Ok(Some(found)) => return Some(Looked::Far(Box::new(found))),
            Ok(None) => {}
            Err(claude::Silent) => return None,
        }
        let silent = seen
            .shell
            .and_then(|shell| look.silent_in(shell, &on_screen));
        silent.is_none().then_some(Looked::Nothing)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| {
        OpError::new(
            UNSEEN,
            "it cannot be told just now what runs on this computer",
        )
    })?;
    Ok(match runs {
        Looked::Here(which::Runs::Claude(record)) => {
            let pid = record.pid;
            match claude::here(*record) {
                Some(found) => Sought::Found(InTab::Claude(Box::new(found))),
                None => Sought::Unread(pid),
            }
        }
        // Its process is there. A server that does not answer is not the same as no Codex.
        Looked::Here(which::Runs::Codex(running)) => {
            let pid = running.pid;
            match codex::find(running).await {
                Some(found) => Sought::Found(InTab::Codex(Box::new(found))),
                None => Sought::Unread(pid),
            }
        }
        Looked::Here(which::Runs::Live(report)) => Sought::Found(InTab::Live(report)),
        Looked::Far(found) => Sought::Found(InTab::Claude(found)),
        Looked::Nothing => Sought::Nothing,
    })
}

/// What was found before, brought up to date with a new look at the pane.
fn carried_on(before: Found, now: Found) -> Found {
    Some(match (before, now?) {
        (Some(InTab::Claude(before)), InTab::Claude(now)) => {
            InTab::Claude(Box::new(claude::carried_on(*before, *now)))
        }
        (Some(InTab::Codex(before)), InTab::Codex(now)) => {
            InTab::Codex(Box::new(codex::carried_on(*before, *now)))
        }
        (_, now) => now,
    })
}

/// Adds what is only on the screen, for an agent whose screen is read.
fn found_seen(found: &Found, snapshot: &mut Snapshot, rows: &[String], cols: usize) {
    if matches!(found, Some(InTab::Claude(_))) {
        claude::seen(snapshot, rows, cols);
    }
}

/// Reads the snapshot of a session; gives the session back with what was
/// learned about it.
async fn look(found: Found) -> (Found, Option<Snapshot>) {
    match found {
        None => (None, None),
        Some(InTab::Claude(mut found)) => tokio::task::spawn_blocking(move || {
            let snapshot = found.snapshot();
            (Some(InTab::Claude(found)), snapshot)
        })
        .await
        .unwrap_or_default(),
        Some(InTab::Codex(mut found)) => {
            let snapshot = found.snapshot().await;
            (Some(InTab::Codex(found)), snapshot)
        }
        Some(InTab::Live(report)) => {
            // A report that cannot be read just now says nothing: what it said last stands.
            // Whether the agent has ended, its process says (`has_ended`).
            let report = report.again().map(Box::new).unwrap_or(report);
            let snapshot = report.snapshot();
            (Some(InTab::Live(report)), Some(snapshot))
        }
    }
}

async fn follow(
    pane: PaneRef,
    key: String,
    mut found: Found,
    mut sent: Option<Snapshot>,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) {
    let here = InPane::new(&pane, &spawner);
    let mut looks = 0;
    // Looks in a row that found nothing, though the agent's process still runs.
    let mut misses = 0;
    // Its process has ended: not only nothing found.
    let mut ended = false;
    log_change(&key, &None, &found, "the first look");
    // What the files said last, and the rows that went with it.
    let mut said = sent.clone();
    let mut shown = Vec::new();
    loop {
        tokio::time::sleep(LOOK_INTERVAL).await;
        looks += 1;
        // Whether it went quiet, for an agent that says everything at once: the connection to it
        // closed, its report cannot be read. That is a reason to look at the pane again soon,
        // and no more than that.
        let told = match &found {
            Some(InTab::Codex(found)) => Some(found.is_gone()),
            Some(InTab::Live(report)) => Some(report.again().is_none()),
            _ => None,
        };
        let regular = looks % FIND_EVERY == 0;
        let soon = told == Some(true) && looks % READ_EVERY == 0;
        if regular || soon {
            match seek(&pane, &spawner).await {
                Ok(sought) => {
                    let was = found.as_ref().map(InTab::has_ended);
                    let kept = found.as_ref().and_then(InTab::pid_here);
                    match means(was, sought.now(kept), misses, regular) {
                        Means::Stays => {}
                        Means::Missed => misses += 1,
                        Means::Changed => {
                            let now = sought.found();
                            misses = 0;
                            let why = match (&now, was) {
                                (Some(_), _) => "found in the pane",
                                (None, Some(true)) => "its process has ended",
                                _ => "not found in the pane any more",
                            };
                            ended = now.is_none() && was.unwrap_or(ended);
                            let before = session_and_name(&found);
                            found = carried_on(found, now);
                            if before != session_and_name(&found) {
                                log_as(&key, before, session_and_name(&found), why);
                            }
                        }
                    }
                }
                // It could not be told what runs: what was found before stands.
                Err(err) if err.code == UNSEEN => {}
                // The pane is gone, or the app closes: nothing more to say.
                Err(_) => return,
            }
        }
        let read = looks % READ_EVERY == 0 || told.is_some();
        if read {
            (found, said) = look(found).await;
        }
        let Ok((rows, cols)) = here.look().await else {
            return;
        };
        if !read && rows == shown {
            continue;
        }
        let mut snapshot = said.clone();
        if let Some(snapshot) = &mut snapshot {
            found_seen(&found, snapshot, &rows, cols);
        }
        shown = rows;
        if snapshot == sent {
            continue;
        }
        let mut data = json!({ "agent": snapshot });
        if snapshot.is_none() && ended {
            data["ended"] = json!(true);
        }
        let event = json!({ "event": "agent", "sub": key, "data": data });
        sent = snapshot;
        if out_tx.send(event.to_string()).await.is_err() {
            return;
        }
    }
}

/// How many looks in a row may find nothing while the agent's process still runs, before it counts as
/// gone from the pane: a record that is being written, a tmux that is slow.
const MISSES: u32 = 2;

fn session_and_name(found: &Found) -> Option<(String, String)> {
    let name = found.as_ref()?.name();
    Some((name, session_of(found).unwrap_or_default()))
}

fn log_change(key: &str, before: &Found, now: &Found, why: &str) {
    log_as(key, session_and_name(before), session_and_name(now), why);
}

/// Every change of what a phone is told about the agent in a tab, with its reason.
fn log_as(key: &str, before: Option<(String, String)>, now: Option<(String, String)>, why: &str) {
    let said = |agent: Option<(String, String)>| match agent {
        Some((name, session)) => format!("{name} {}", session.get(..8).unwrap_or(&session)),
        None => "no agent".to_owned(),
    };
    log::info!("phone, tab {key}: {} -> {}, {why}", said(before), said(now));
}

/// A line from a phone for the log (`client.note`): why it changed between the conversation and the
/// terminal.
pub(super) fn note(args: &Value) -> OpResult {
    let text = args.get("text").and_then(Value::as_str).unwrap_or_default();
    let line: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
    if !line.is_empty() {
        log::info!("phone says: {line}");
    }
    Ok(json!({}))
}

/// A pane of this app.
struct InPane {
    pane: PaneRef,
    spawner: BridgeSpawner,
}

impl InPane {
    /// What was typed to start what runs in the pane, and whether a secret in it is hidden.
    async fn typed(&self) -> Option<(String, bool)> {
        let pane = self.pane.clone();
        let asked = self.spawner.spawn(move |_, ctx| {
            let terminal_view = pane.terminal_view(ctx).ok()?;
            let model = terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
            let model = model.lock();
            state::running_command(&model)
        });
        asked.await.ok().flatten()
    }

    fn new(pane: &PaneRef, spawner: &BridgeSpawner) -> Self {
        Self {
            pane: pane.clone(),
            spawner: spawner.clone(),
        }
    }
}

impl Pane for InPane {
    async fn look(&self) -> Result<(Vec<String>, usize), OpError> {
        let pane = self.pane.clone();
        self.spawner
            .spawn(move |_, ctx| {
                let terminal_view = pane.terminal_view(ctx)?;
                let model = terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
                let model = model.lock();
                Ok::<_, OpError>(mirror::program_rows(&model))
            })
            .await
            .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?
    }

    async fn run(&self, command: &str) -> Result<(), OpError> {
        // The pane's own shell takes a command as Varp gives it one. It may still be told that
        // the last one has ended.
        for _ in 0..50 {
            let (pane, command) = (self.pane.clone(), command.to_owned());
            let taken = self
                .spawner
                .spawn(move |_, ctx| ops::run_at_prompt(&pane, &command, ctx))
                .await
                .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))??;
            if taken {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The shell of another program that runs there: tmux, or a connection.
        self.press(command.as_bytes()).await?;
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.press(b"\r").await
    }

    async fn press(&self, keys: &[u8]) -> Result<(), OpError> {
        let (pane, keys) = (self.pane.clone(), keys.to_vec());
        self.spawner
            .spawn(move |_, ctx| ops::write(&pane, keys, ctx))
            .await
            .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?
    }
}

/// The panes in which something is being done for a client: one thing at a
/// time, whichever client asks.
static AT_WORK: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

struct AtWork(String);

impl AtWork {
    fn begin(key: String) -> Option<Self> {
        let first = AT_WORK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone());
        // Made only for the first: one that is dropped takes the key out, and waits for the lock.
        first.then(|| Self(key))
    }
}

impl Drop for AtWork {
    fn drop(&mut self) {
        AT_WORK
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// What stands in front of a pane's key while its agent is started again.
const STARTS_AGAIN: &str = "again:";

/// Whether the agent in a pane is being started again: the pane is at its prompt for a moment, and
/// that is not how it is left.
pub(super) fn starts_again(tab: &str, pane: &str) -> bool {
    let at_work = AT_WORK.lock().unwrap_or_else(PoisonError::into_inner);
    at_work.contains(&format!("{STARTS_AGAIN}{tab}"))
        || at_work.contains(&format!("{STARTS_AGAIN}{tab}/{pane}"))
}

/// The session in the pane, by the id clients know it by; `None` when there is none, or it is
/// not known which.
fn session_of(found: &Found) -> Option<String> {
    match found.as_ref()? {
        InTab::Claude(found) => Some(found.session().to_owned()),
        InTab::Codex(found) => found.session().map(str::to_owned),
        InTab::Live(report) => Some(report.session()),
    }
}

/// What came of the messages that were sent with `once`, by their names, the newest
/// [`TypedOnce::MOST`] of them. One that is still being sent has its place here already.
struct SaidOnce(VecDeque<(String, Arc<OnceCell<OpResult>>)>);

static SAID: Mutex<SaidOnce> = Mutex::new(SaidOnce(VecDeque::new()));

impl SaidOnce {
    fn under(&mut self, name: &str) -> Arc<OnceCell<OpResult>> {
        if let Some((_, said)) = self.0.iter().find(|(known, _)| known == name) {
            return said.clone();
        }
        if self.0.len() == TypedOnce::MOST {
            self.0.pop_front();
        }
        let said = Arc::new(OnceCell::new());
        self.0.push_back((name.to_owned(), said.clone()));
        said
    }
}

/// Sends a message (`say`) unless one was sent under this name before: then this is what came of
/// that one. A phone whose connection died sends its message again over the next, because it
/// cannot know whether the first try arrived. That one goes on without its phone and may still be
/// under way: then it is waited for. A panic of it is an answer like any other (`whole`), and when
/// it was broken off, whoever waits sends the message.
async fn said_once(name: &str, say: impl Future<Output = OpResult>) -> OpResult {
    let said = SAID
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .under(name);
    said.get_or_init(|| whole(say)).await.clone()
}

/// `agent.do`: asks the agent in a pane for something, with its own keys or
/// through its server. The answer comes when it is done. A message may have a name (`once`).
pub(super) async fn do_op(args: &Value, spawner: BridgeSpawner) -> OpResult {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    let once = text("once")
        .filter(|name| !name.is_empty() && name.len() <= TypedOnce::LONGEST)
        .filter(|_| matches!(text("do"), Some("say" | "lead" | "unlead")));
    match once {
        Some(name) => said_once(name, ask(args, spawner)).await,
        None => ask(args, spawner).await,
    }
}

/// [`do_op`], whether or not it was asked for before.
async fn ask(args: &Value, spawner: BridgeSpawner) -> OpResult {
    let (pane, key) = key(args)?;
    let task = screen::Task::from_args(args)?;
    // A model for many tabs at once from the phone (`agent.do.confirm`).
    let confirm = args.get("confirm").and_then(Value::as_bool) == Some(true);
    let _at_work = AtWork::begin(key)
        .ok_or_else(|| OpError::new("busy", "something is still being done in this pane"))?;
    let found = find(&pane, &spawner).await?;
    let session = session_of(&found);
    // Only the session that was picked: by its turn another may be in the pane (`many`).
    if let Some(expect) = args.get("expect").and_then(Value::as_str) {
        let kept_only = found.as_ref().is_some_and(InTab::is_kept_only);
        // A session that is only known from before is not known well enough to type into. One
        // thing is: the answer to a question that stands on the screen right now.
        let answers = match &task {
            screen::Task::Answer { question, .. } if kept_only => {
                claude::act::asks(&InPane::new(&pane, &spawner), question).await?
            }
            _ => false,
        };
        expected(expect, session.as_deref(), kept_only, answers)?;
    }
    // To lead and to lead no longer go by what is remembered of the conversation (`leads`).
    let to_lead = match args.get("do").and_then(Value::as_str) {
        Some("lead") => Some(true),
        Some("unlead") => Some(false),
        _ => None,
    };
    let marked = to_lead.and_then(|_| conversation(&found));
    // In whichever tab it is asked: the words are said to a conversation by one at a time.
    let _same_mark = match &marked {
        Some(of) => {
            let key = format!("lead:{}:{}", of.agent, of.session);
            Some(AtWork::begin(key).ok_or_else(|| {
                OpError::new("busy", "something is still being done with this session")
            })?)
        }
        None => None,
    };
    // A session may be shown in two tabs, and be asked under its tab or its pane: a command is
    // typed into it by one at a time.
    let _same_session = match (&task, session) {
        (
            screen::Task::Restart { .. } | screen::Task::Model(_) | screen::Task::Effort(_),
            Some(session),
        ) => Some(AtWork::begin(format!("session:{session}")).ok_or_else(|| {
            OpError::new("busy", "something is still being done with this session")
        })?),
        _ => None,
    };
    let found = match found {
        Some(InTab::Claude(found)) if matches!(task, screen::Task::Restart { .. }) => {
            let screen::Task::Restart {
                stop_tasks,
                one_of_all,
            } = task
            else {
                unreachable!()
            };
            let in_pane = InPane::new(&pane, &spawner);
            let wish = claude::restart::Wish {
                stop_tasks,
                one_of_all,
                typed: in_pane.typed().await,
            };
            let _told = AtWork::begin(format!("{STARTS_AGAIN}{}", pane.key()));
            return claude::restart::restart(found, &in_pane, wish).await;
        }
        found => found,
    };
    let done = async {
        match found {
            Some(InTab::Codex(mut found)) => found.run(task).await?,
            Some(InTab::Live(report)) => report.run(task).await?,
            // Also one whose session was not found: its screen says the rest.
            _ => {
                let in_pane = InPane::new(&pane, &spawner);
                match task {
                    screen::Task::Model(id) if confirm => {
                        claude::act::switch_model(&in_pane, &id).await?;
                    }
                    task => claude::act::run(&in_pane, task).await?,
                }
            }
        }
        Ok::<(), OpError>(())
    };
    match to_lead {
        Some(to_lead) => leads::told(marked, to_lead, done).await,
        None => done.await.map(|()| json!({})),
    }
}

/// The conversation in a pane as a mark knows it (`leads`): one of this computer, by the id its
/// agent gives it. `None` for a session of another machine, and where the agent gives its
/// conversation no id of its own or that id is not known.
fn conversation(found: &Found) -> Option<leads::Conversation> {
    let in_tab = found.as_ref()?;
    let session = match in_tab {
        InTab::Claude(found) if found.is_far() => return None,
        InTab::Claude(found) => found.session().to_owned(),
        InTab::Codex(found) => found.session()?.to_owned(),
        InTab::Live(report) => report.conversation()?,
    };
    Some(leads::Conversation {
        agent: in_tab.name(),
        session,
    })
}

/// Whether the session that was found in the pane is the one a client means (`expect`), and is
/// known well enough for what the client asks. `kept_only`: it is a session of another machine
/// that the pane showed before and that nothing on the screen names now; the pane may have left
/// it since (the tmux over there shows something else). Such a one is typed into for one thing
/// only, `answers`: the answer to a question that stands on the screen right now.
fn expected(
    expect: &str,
    session: Option<&str>,
    kept_only: bool,
    answers: bool,
) -> Result<(), OpError> {
    let left_alone = || {
        OpError::new(
            "unavailable",
            "Left alone, its session was not found just now",
        )
    };
    match session {
        Some(session) if session != expect => Err(OpError::new(
            "stale",
            "that session is no longer in this tab",
        )),
        Some(_) if kept_only && !answers => Err(left_alone()),
        Some(_) => Ok(()),
        // It ended, or its computer does not answer, or a question stands where its name was.
        None => Err(left_alone()),
    }
}

/// `agent.addon {"do": "status" | "install" | "remove"}`: the helper for
/// Claude Code on this Mac. `install` is only ever sent after the person said
/// yes to it: it changes Claude Code's settings.
pub(super) async fn addon_op(args: Value) -> OpResult {
    let what = args
        .get("do")
        .and_then(Value::as_str)
        .unwrap_or("status")
        .to_owned();
    tokio::task::spawn_blocking(move || {
        let home = dirs::home_dir().ok_or_else(|| OpError::new("unavailable", "no home folder"))?;
        let addon = addon::Addon::new(&home, super::sessions::folders(&home));
        let failed = |err: addon::Problem| OpError::new("unavailable", err.0);
        match what.as_str() {
            "status" => {}
            "install" => addon.install().map_err(failed)?,
            "remove" => addon.remove().map_err(failed)?,
            other => {
                return Err(OpError::bad_request(format!(
                    "do: status, install or remove, not {other:?}"
                )));
            }
        }
        Ok(json!({ "agent": "claude", "installed": addon.installed(), "possible": addon.possible() }))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the settings could not be read"))?
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    use super::{
        AtWork, ID_MOST, MISSES, Means, Now, OpError, OpResult, SaidOnce, Sought, TypedOnce,
        Wanted, expected, means, plain, said_once,
    };

    /// What `agent.do` remembered is what the list of sessions says: by the agent and the id of
    /// its conversation, and no longer once it was taken back.
    #[tokio::test]
    async fn the_list_says_who_was_told_to_lead() {
        use super::leads::{self, Conversation};
        use super::{LEAD, UNLEAD, lead_since};

        let maple = || {
            Some(Conversation {
                agent: "claude".to_owned(),
                session: "maple-told-to-lead".to_owned(),
            })
        };
        let said = || async { Ok::<(), OpError>(()) };
        assert_eq!(lead_since("claude", "maple-told-to-lead"), None);
        let answer = leads::told(maple(), true, said()).await.unwrap();
        let since = answer["lead"].as_u64().expect("since when");
        assert_eq!(answer["new"], true);
        assert_eq!(lead_since("claude", "maple-told-to-lead"), Some(since));
        // Another agent's conversation of that id, and another conversation, do not lead.
        assert_eq!(lead_since("codex", "maple-told-to-lead"), None);
        assert_eq!(lead_since("claude", "ash-was-not-told"), None);
        let again = leads::told(maple(), true, said()).await.unwrap();
        assert_eq!(again, json!({ "lead": since, "new": false }));
        let ended = leads::told(maple(), false, said()).await.unwrap();
        assert_eq!(ended, json!({ "was": true }));
        assert_eq!(lead_since("claude", "maple-told-to-lead"), None);
        // The two messages are told apart.
        assert_ne!(LEAD, UNLEAD);
    }

    /// The id of a thread is a plain part of a file's name, or the request is refused before
    /// anything is looked for.
    #[test]
    fn an_id_is_a_plain_part_of_a_name() {
        for id in ["a1", "A-b_9", &"a".repeat(ID_MOST)] {
            assert!(plain(id), "{id}");
        }
        let long = "a".repeat(ID_MOST + 1);
        for id in [
            "", ".", "..", "../a1", "a/b", "a.b", "a b", "a\u{e9}", "a\n", &long,
        ] {
            assert!(!plain(id), "{id}");
            let refused = Wanted::from_args("agent.thread", &json!({ "tab": "1", "id": id }));
            assert_eq!(refused.unwrap_err().code, "bad_request", "{id}");
        }
        let code =
            |args: Value| Wanted::from_args("agent.thread", &args).map_err(|error| error.code);
        assert_eq!(code(json!({ "tab": "1" })), Err("bad_request"));
        assert_eq!(code(json!({ "tab": "1", "id": 7 })), Err("bad_request"));
        assert_eq!(
            code(json!({ "tab": "1", "id": "a1", "before": "soon" })),
            Err("bad_request")
        );
        assert_eq!(
            code(json!({ "tab": "1", "id": "a1", "before": 40 })),
            Ok(Wanted::Thread {
                id: "a1".to_owned(),
                before: Some(40)
            })
        );
        // The others take no id.
        assert_eq!(
            Wanted::from_args("agent.threads", &json!({})).ok(),
            Some(Wanted::Threads)
        );
        assert_eq!(
            Wanted::from_args("agent.plan", &json!({})).ok(),
            Some(Wanted::Plan)
        );
    }

    /// A phone sends its message again over a new connection while the first try is still under
    /// way: the agent is told once, and both hear what came of it. So does whoever asks later.
    #[tokio::test]
    async fn a_message_that_is_sent_again_is_said_once() {
        let said = Arc::new(AtomicUsize::new(0));
        let say = |let_go: oneshot::Receiver<()>| {
            let said = said.clone();
            async move {
                said.fetch_add(1, Ordering::Relaxed);
                let _ = let_go.await;
                Err::<Value, _>(OpError::new("busy", "the agent is busy"))
            }
        };
        let (let_go, held) = oneshot::channel();
        let first = tokio::spawn(said_once("FERN-say", say(held)));
        let second = tokio::spawn(said_once("FERN-say", say(oneshot::channel().1)));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!first.is_finished() && !second.is_finished());
        let _ = let_go.send(());
        for outcome in [
            first.await.expect("it ended"),
            second.await.expect("it ended"),
            said_once("FERN-say", say(oneshot::channel().1)).await,
        ] {
            assert_eq!(outcome.expect_err("what came of the first").code, "busy");
        }
        assert_eq!(said.load(Ordering::Relaxed), 1);
        // Another name is another message.
        let (_, broken_off) = oneshot::channel();
        assert!(said_once("PINE-say", say(broken_off)).await.is_err());
        assert_eq!(said.load(Ordering::Relaxed), 2);
    }

    async fn panics() -> OpResult {
        panic!("made for the test")
    }

    /// Whoever waits for the first try hears of it also when that ends in a panic, and sends the
    /// message when it was broken off.
    #[tokio::test]
    async fn nobody_waits_for_ever_for_the_first_try() {
        let code = |result: OpResult| result.map_err(|error| error.code);
        assert_eq!(
            code(said_once("MAPLE-say", panics()).await),
            Err("internal")
        );
        let again = said_once("MAPLE-say", async { Ok(json!("said twice")) }).await;
        assert_eq!(code(again), Err("internal"));

        let first = tokio::spawn(said_once("ASH-say", std::future::pending()));
        let second = tokio::spawn(said_once("ASH-say", async { Ok(json!("said")) }));
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(!second.is_finished());
        first.abort();
        assert_eq!(code(second.await.expect("it ended")), Ok(json!("said")));
    }

    #[test]
    fn only_the_newest_names_of_messages_are_kept() {
        let mut said = SaidOnce(VecDeque::new());
        let fern = said.under("FERN");
        assert!(Arc::ptr_eq(&fern, &said.under("FERN")));
        for number in 0..TypedOnce::MOST {
            said.under(&format!("PINE-{number}"));
        }
        assert_eq!(said.0.len(), TypedOnce::MOST);
        assert!(!Arc::ptr_eq(&fern, &said.under("FERN")));
    }

    /// Not known is not gone: only its process says that an agent has ended.
    #[test]
    fn what_a_look_at_the_pane_means() {
        let (runs, ended, none) = (Some(false), Some(true), None);
        // An agent in the pane is what the pane shows, whatever was there before.
        for was in [runs, ended, none] {
            assert_eq!(means(was, Now::Agent, 0, true), Means::Changed);
        }
        // Nothing found while its process runs: it stays for some looks in a row.
        for misses in 0..MISSES {
            assert_eq!(means(runs, Now::Nothing, misses, true), Means::Missed);
        }
        assert_eq!(means(runs, Now::Nothing, MISSES, true), Means::Changed);
        // A look in between, made because the agent went quiet, is not one of them.
        assert_eq!(means(runs, Now::Nothing, 0, false), Means::Stays);
        assert_eq!(means(runs, Now::Nothing, MISSES, false), Means::Changed);
        // Its process has ended: gone at once.
        assert_eq!(means(ended, Now::Nothing, 0, true), Means::Changed);
        assert_eq!(means(ended, Now::Nothing, 0, false), Means::Changed);
        assert_eq!(means(none, Now::Nothing, 0, true), Means::Changed);
        // An agent that cannot be asked just now (the connection to it closed, its server is
        // busy) is still there, for however many looks.
        let unread = Now::Unread { same: true };
        assert_eq!(means(runs, unread, 0, true), Means::Stays);
        assert_eq!(means(runs, unread, MISSES + 5, true), Means::Stays);
        assert_eq!(means(runs, unread, 0, false), Means::Stays);
        // The one before has ended and another is starting in its place.
        assert_eq!(means(ended, unread, 0, true), Means::Changed);
    }

    /// The pane showed one agent, and now the process of another is in it that cannot be asked
    /// (a tmux went to another window, where a Codex runs whose server does not answer). The
    /// one before still runs, and is not what the pane shows.
    #[test]
    fn an_agent_that_cannot_be_asked_is_not_the_one_from_before() {
        let (runs, none) = (Some(false), None);
        let other = Now::Unread { same: false };
        assert_eq!(means(runs, other, 0, true), Means::Changed);
        assert_eq!(means(runs, other, 0, false), Means::Changed);
        assert_eq!(means(none, other, 0, true), Means::Changed);
        // Which one it is, the process says.
        assert_eq!(Sought::Unread(41).now(Some(41)), Now::Unread { same: true });
        assert_eq!(
            Sought::Unread(41).now(Some(40)),
            Now::Unread { same: false }
        );
        // The one before runs on another machine, or there was none.
        assert_eq!(Sought::Unread(41).now(None), Now::Unread { same: false });
        assert_eq!(Sought::Nothing.now(Some(41)), Now::Nothing);
        // And what was found is nothing then: no agent is told for the pane.
        assert!(Sought::Unread(41).found().is_none());
    }

    /// `agent.do` with `expect`: only the session that was picked, and one that is only known
    /// from before is typed into for nothing but the answer to a question on the screen.
    #[test]
    fn a_session_known_from_before_only_is_not_typed_into() {
        let code = |result: Result<(), super::OpError>| result.err().map(|error| error.code);
        // The name on the screen (or its process here) says that it is the one.
        assert_eq!(code(expected("fern", Some("fern"), false, false)), None);
        assert_eq!(
            code(expected("fern", Some("pine"), false, false)),
            Some("stale")
        );
        assert_eq!(
            code(expected("fern", None, false, false)),
            Some("unavailable")
        );
        // Known from before only: the pane may show a shell of the other machine by now, or
        // another session that asks. Nothing is typed.
        assert_eq!(
            code(expected("fern", Some("fern"), true, false)),
            Some("unavailable")
        );
        // A question the screen shows right now is answered.
        assert_eq!(code(expected("fern", Some("fern"), true, true)), None);
        // Another session is another session, however it is known.
        assert_eq!(
            code(expected("fern", Some("pine"), true, true)),
            Some("stale")
        );
    }

    /// The second is refused at once, without letting go of what the first holds. (It waited for
    /// ever, and with it everything a phone asked for.)
    #[test]
    fn one_at_a_time() {
        let (told, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let key = || "test:one-at-a-time".to_owned();
            let first = AtWork::begin(key());
            let second = AtWork::begin(key());
            let third = AtWork::begin(key());
            let was = (first.is_some(), second.is_some(), third.is_some());
            drop(first);
            let _ = told.send((was, AtWork::begin(key()).is_some()));
        });
        let said = heard.recv_timeout(std::time::Duration::from_secs(5));
        assert_eq!(said, Ok(((true, false, false), true)));
    }
}
