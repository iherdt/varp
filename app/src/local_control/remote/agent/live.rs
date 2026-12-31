//! Agents that report themselves, in an open format.
//!
//! Claude Code and Codex have an adapter each, which knows where they keep
//! what. Every other agent can say it itself: it, a plugin or a hook of it
//! writes one JSON file into `~/.varp/agents/live/` and replaces it whenever
//! something changes. The file says which process it is about, and that is
//! how the pane is found: the process runs in what the pane shows (`keeper`).
//!
//! The fields are those of a [`Snapshot`], with these instead of `screen`:
//!
//! - `pid`: the agent's process. When it has ended, the file is removed.
//! - `activity`, `question`: what it does, and what it wants to know.
//! - `chat`: a file with the conversation, one item in each line (the items
//!   of `chat.open`). It only grows. Another conversation is another file.
//! - `socket`: a Unix socket on which it takes requests, one for each
//!   connection: a line with what `agent.do` was asked for, answered with a
//!   line, `{}` or `{"error": {"code", "message"}}`.
//!
//! Only what is in `can` is offered, and without a socket only what a client
//! types into the terminal. A file that is not right is passed over; a field
//! that is not right is left out.
//!
//! `protocol/AGENT-REPORT.md` of the phone app describes the format for
//! somebody who writes such a report.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;

use super::super::OpError;
use super::super::keeper::{Look, Place, Seen};
use super::super::sessions::{self, Processes};
use super::screen::{About, Answer, AnswerKind, Question, Screen, Task, stale};
use super::{
    Choice, Choices, Doing, FORMAT_VERSION, Kind, Meter, Model, Session, Snapshot, Source, State,
};

/// A report is a page, not an archive.
const LARGEST: u64 = 512 * 1024;

/// The answer to a request.
const LARGEST_ANSWER: u64 = 64 * 1024;

/// How long an agent gets to do what it was asked.
const DONE_WITHIN: Duration = Duration::from_secs(20);

/// The list of processes may be a little older than a report.
const SURELY_OLDER: Duration = Duration::from_secs(60);

/// A process starts before it reports, by clocks that differ in how exact
/// they are.
const SAME_START: u64 = 2_000;

/// What needs the agent's socket.
const ASKED: [&str; 4] = ["say", "interrupt", "model", "effort"];

/// What a client does by typing.
const TYPED: [&str; 2] = ["message", "commands"];

/// Where agents put their reports.
fn folder(home: &Path) -> PathBuf {
    home.join(".varp").join("agents").join("live")
}

/// Makes the folder. That it is there tells an agent that somebody reads.
pub(super) fn welcome(home: &Path) {
    let folder = folder(home);
    let made = std::fs::create_dir_all(&folder)
        .and_then(|()| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)));
    if let Err(err) = made {
        log::warn!("the folder for reports of agents could not be made: {err}");
    }
}

/// What an agent said last.
#[derive(Debug, Clone, PartialEq)]
pub(in super::super) struct Report {
    file: PathBuf,
    pid: u32,
    /// When it was written, in milliseconds since 1970.
    at: u64,
    said: Value,
}

/// The text of a field, on one line.
fn line(value: &Value, longest: usize) -> Option<String> {
    let text = value.as_str()?;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    (!text.is_empty()).then(|| text.chars().take(longest).collect())
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn choices(value: &Value) -> Vec<Choice> {
    list(value)
        .iter()
        .take(500)
        .filter_map(|choice| {
            let id = line(&choice["id"], 200)?;
            let name = line(&choice["name"], 100).unwrap_or_else(|| id.clone());
            Some(Choice {
                id: id.into(),
                name: name.into(),
            })
        })
        .collect()
}

fn question(value: &Value) -> Option<Question> {
    let choices: Vec<Answer> = list(&value["choices"])
        .iter()
        .filter_map(|choice| {
            Some(Answer {
                id: u32::try_from(choice["id"].as_u64()?).ok()?,
                text: line(&choice["text"], 500)?,
                kind: match choice["kind"].as_str() {
                    Some("yes") => AnswerKind::Yes,
                    Some("no") => AnswerKind::No,
                    _ => AnswerKind::Other,
                },
            })
        })
        .collect();
    Some(Question {
        id: line(&value["id"], 200)?,
        about: About::Step,
        title: line(&value["title"], 200).unwrap_or_default(),
        details: list(&value["details"])
            .iter()
            .take(400)
            .filter_map(|detail| Some(detail.as_str()?.chars().take(500).collect()))
            .collect(),
        text: value["text"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(4000)
            .collect(),
        selected: choices.first()?.id,
        choices,
    })
}

/// Where `path` really is, when that is in `folder` or below it: as it is written (never
/// through `..`), and once every link on the way is followed. A link in the folder that leads
/// to a file in the folder is taken, and what comes back is the file it leads to. A path that
/// leads nowhere, or out of the folder, gives nothing.
///
/// What is checked is what is given back: whoever opens the file opens the path that was
/// looked at, and not one that a link may lead elsewhere from by then.
fn kept_in(folder: &Path, path: &Path) -> Option<PathBuf> {
    let climbs = path
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir));
    if climbs {
        return None;
    }
    let (folder, real) = (folder.canonicalize().ok()?, path.canonicalize().ok()?);
    (real != folder && real.starts_with(&folder)).then_some(real)
}

impl Report {
    fn read(file: &Path) -> Option<Self> {
        // The file itself, in the folder of the reports: a link to a file elsewhere is none.
        let meta = std::fs::symlink_metadata(file).ok()?;
        if !meta.is_file() || meta.len() > LARGEST {
            return None;
        }
        let said: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        if said["v"].as_u64() != Some(FORMAT_VERSION.into()) {
            return None;
        }
        line(&said["agent"]["id"], 40)?;
        Some(Self {
            file: file.to_owned(),
            pid: u32::try_from(said["pid"].as_u64()?)
                .ok()
                .filter(|pid| *pid > 1)?,
            at: super::millis(meta.modified().ok()?),
            said,
        })
    }

    /// A file it names, beside the report: in the folder of the reports or below it, by its
    /// name there or by its whole path. Never through `..` or through a link that leads out of
    /// the folder, and only a file of this user: a report cannot have a phone read a file, or
    /// write to a socket, that is not the agent's own. A link inside the folder that leads to a
    /// file inside the folder is accepted. What comes back is where the file really is, with
    /// every link followed ([`kept_in`]): the path that was checked is the path that is used,
    /// and the conversation is opened without following a link in its place (`transcript`).
    fn beside(&self, field: &str) -> Option<PathBuf> {
        use std::os::unix::fs::MetadataExt as _;
        let name = self.said[field].as_str().filter(|name| !name.is_empty())?;
        let folder = self.file.parent()?;
        let real = kept_in(folder, &folder.join(name))?;
        let owner = std::fs::symlink_metadata(&real).ok()?.uid();
        // SAFETY: getuid cannot fail.
        (owner == unsafe { libc::getuid() }).then_some(real)
    }

    fn socket(&self) -> Option<PathBuf> {
        self.beside("socket").filter(|socket| socket.exists())
    }

    /// The file of the conversation, when the agent gives one.
    pub(in super::super) fn chat(&self) -> Option<PathBuf> {
        self.beside("chat").filter(|chat| chat.is_file())
    }

    /// The process that reports.
    pub(in super::super) fn pid(&self) -> u32 {
        self.pid
    }

    pub(in super::super) fn session(&self) -> String {
        self.conversation()
            .unwrap_or_else(|| format!("pid-{}", self.pid))
    }

    /// The id the agent itself gives its conversation, when it says one: what holds when the
    /// agent is started again in the same conversation.
    pub(in super::super) fn conversation(&self) -> Option<String> {
        line(&self.said["session"]["id"], 200)
    }

    fn can(&self) -> Vec<&'static str> {
        // Who says nothing about it has a prompt like every other.
        if self.said["can"].is_null() {
            return vec!["message"];
        }
        let asked = self.socket().map_or(&[][..], |_| &ASKED[..]);
        TYPED
            .iter()
            .chain(asked)
            .copied()
            .filter(|word| list(&self.said["can"]).iter().any(|can| can == word))
            .collect()
    }

    /// The question it waits with, when there is a way to answer it.
    fn question(&self) -> Option<Question> {
        self.socket()?;
        question(&self.said["question"])
    }

    fn doing(&self) -> Option<Doing> {
        match self.said["state"]["is"].as_str()? {
            "working" => Some(Doing::Working),
            "asking" => Some(Doing::Asking),
            "idle" => Some(Doing::Idle),
            _ => None,
        }
    }

    fn meters(&self) -> Vec<Meter> {
        list(&self.said["meters"])
            .iter()
            .filter_map(|meter| {
                let (used, size) = (meter["used"].as_u64(), meter["size"].as_u64());
                let percent = meter["percent"].as_f64().or_else(|| {
                    let size = size.filter(|size| *size > 0)?;
                    Some(used? as f64 / size as f64 * 100.)
                })?;
                let resets_at = meter["resets_at"].as_u64();
                // It has started over since: what is used now is not known.
                if resets_at.is_some_and(|resets_at| resets_at <= super::now()) {
                    return None;
                }
                let id = line(&meter["id"], 60)?;
                Some(Meter {
                    label: line(&meter["label"], 40).unwrap_or_else(|| id.clone()),
                    id,
                    percent: percent.round().clamp(0., 100.) as u8,
                    used,
                    size,
                    resets_at,
                    source: Source::Reported,
                    at: meter["at"].as_u64().unwrap_or(self.at),
                })
            })
            .take(8)
            .collect()
    }

    /// How many agents of its own it says it has at work: a whole number from 1 on.
    fn helpers(&self) -> Option<u32> {
        let working = self.said["helpers"].as_u64()?;
        u32::try_from(working).ok().filter(|working| *working > 0)
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        let said = &self.said;
        let id = line(&said["agent"]["id"], 40).unwrap_or_default();
        let name = line(&said["agent"]["name"], 40).unwrap_or_else(|| id.clone());
        let doing = self.doing();
        Snapshot {
            v: FORMAT_VERSION,
            agent: Kind {
                id: id.into(),
                name: name.into(),
            },
            session: Session {
                id: self.session(),
                name: line(&said["session"]["name"], 200).unwrap_or_default(),
                cwd: line(&said["session"]["cwd"], 1000).unwrap_or_default(),
                far: false,
                run: None,
            },
            state: doing.map(|is| State {
                is,
                since: said["state"]["since"].as_u64(),
            }),
            model: line(&said["model"]["id"], 200).map(|id| Model {
                name: line(&said["model"]["name"], 100).unwrap_or_else(|| id.clone()),
                id,
            }),
            effort: line(&said["effort"], 60),
            tokens: said["tokens"].as_u64(),
            meters: self.meters(),
            unseen: None,
            helpers: self.helpers(),
            screen: Some(Screen {
                ready: doing != Some(Doing::Asking),
                activity: line(&said["activity"], 120),
                question: self.question(),
                menu: None,
            }),
            can: self.can(),
            choices: Choices {
                models: choices(&said["choices"]["models"]),
                efforts: choices(&said["choices"]["efforts"]),
            },
        }
    }

    /// The same report as it is now. `None` when it cannot be read just now, which says nothing
    /// about the agent (see `has_ended`).
    pub(super) fn again(&self) -> Option<Self> {
        Self::read(&self.file).filter(|now| now.pid == self.pid)
    }

    /// Whether its process has ended: the one sure sign that the agent is gone. The process
    /// says it; a report that is missing or cannot be read does not.
    pub(super) fn has_ended(&self) -> bool {
        !runs_its(&self.file, self.pid, self.at)
    }

    /// The report in the words of the tab list.
    pub(in super::super) fn listed(&self) -> super::codex::Listed {
        let snapshot = self.snapshot();
        let restarts = snapshot.can.contains(&"restart");
        super::codex::Listed {
            helpers: snapshot.helpers,
            agent: snapshot.agent,
            id: snapshot.session.id,
            name: snapshot.session.name,
            cwd: snapshot.session.cwd,
            status: match self.doing() {
                Some(Doing::Working) => "busy",
                Some(Doing::Asking) => "waiting",
                Some(Doing::Idle) => "idle",
                None => "",
            },
            updated: snapshot
                .state
                .and_then(|state| state.since)
                .unwrap_or(self.at),
            restarts,
        }
    }

    /// `agent.do`.
    pub(super) async fn run(&self, task: Task) -> Result<(), OpError> {
        let now = self
            .again()
            .ok_or_else(|| OpError::not_found("the agent in this pane has ended"))?;
        let snapshot = now.snapshot();
        let name = &snapshot.agent.name;
        let offered =
            |word: &str| {
                snapshot.can.contains(&word).then_some(()).ok_or_else(|| {
                    OpError::bad_request(format!("{name} does not offer {word:?} here"))
                })
            };
        let one_of = |choices: &[Choice], id: &str| {
            choices
                .iter()
                .any(|choice| choice.id == id)
                .then_some(())
                .ok_or_else(|| OpError::bad_request(format!("{id:?} is not a choice of {name}")))
        };
        let request = match task {
            Task::Answer { question, choice } => {
                let asked = snapshot.screen.as_ref().and_then(|s| s.question.as_ref());
                let asked = asked.filter(|q| q.id == question).ok_or_else(stale)?;
                if !asked.choices.iter().any(|known| known.id == choice) {
                    return Err(OpError::bad_request(format!(
                        "choice: {choice} is not offered"
                    )));
                }
                json!({ "do": "answer", "question": question, "choice": choice })
            }
            Task::Interrupt => {
                offered("interrupt")?;
                json!({ "do": "interrupt" })
            }
            Task::Say(text) => {
                offered("say")?;
                json!({ "do": "say", "text": text })
            }
            Task::Model(id) => {
                offered("model")?;
                one_of(&snapshot.choices.models, &id)?;
                json!({ "do": "model", "id": id })
            }
            Task::Effort(id) => {
                offered("effort")?;
                one_of(&snapshot.choices.efforts, &id)?;
                json!({ "do": "effort", "id": id })
            }
            Task::Restart { .. } => {
                offered("restart")?;
                json!({ "do": "restart" })
            }
            Task::Connectors
            | Task::MenuPick { .. }
            | Task::MenuPage { .. }
            | Task::MenuBack { .. }
            | Task::MenuLeave
            | Task::Rewind { .. } => {
                return Err(OpError::bad_request(format!(
                    "{name} cannot be asked for that"
                )));
            }
        };
        let socket = now.socket().ok_or_else(stale)?;
        // The conversation it is meant for: the agent may have gone to another.
        let mut request = request;
        request["session"] = json!(snapshot.session.id);
        match tokio::time::timeout(DONE_WITHIN, ask(&socket, &request)).await {
            Ok(answer) => answer,
            Err(_) => Err(OpError::new(
                "unavailable",
                format!("{name} did not answer"),
            )),
        }
    }
}

/// Sends one request and reads what became of it.
async fn ask(socket: &Path, request: &Value) -> Result<(), OpError> {
    let gone = |_| OpError::new("unavailable", "the agent does not take requests any more");
    let mut stream = UnixStream::connect(socket).await.map_err(gone)?;
    stream
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(gone)?;
    let mut answer = Vec::new();
    BufReader::new(stream.take(LARGEST_ANSWER))
        .read_until(b'\n', &mut answer)
        .await
        .map_err(gone)?;
    let answer: Value = serde_json::from_slice(&answer)
        .map_err(|_| OpError::new("unavailable", "the agent gave no answer"))?;
    let error = &answer["error"];
    if error.is_null() {
        return Ok(());
    }
    let code = match error["code"].as_str() {
        Some("stale") => "stale",
        Some("busy") => "busy",
        Some("draft") => "draft",
        Some("not_found") => "not_found",
        Some("bad_request") => "bad_request",
        _ => "unavailable",
    };
    let message = line(&error["message"], 500);
    Err(OpError::new(
        code,
        message.unwrap_or_else(|| "the agent did not do it".to_owned()),
    ))
}

/// Whether the process that has a report's number now is the one the report is about: it was
/// started before the report was written at `at`. `started` is `None` when no process has
/// that number.
fn is_its(started: Option<u64>, at: u64) -> bool {
    started.is_some_and(|started| started <= at.saturating_add(SAME_START))
}

/// As [`is_its`], for a system where the time a process began is worked out from the clock as
/// it is now (`sessions::START_IS_KEPT`): a clock that is set forward moves that time past the
/// report, for every process at once. There a report that was taken for its process before
/// stays its for as long as the same program has the number: `taken` is the program then,
/// `program` the one now.
fn is_its_still(started: Option<u64>, at: u64, taken: Option<&str>, program: Option<&str>) -> bool {
    started.is_some() && (is_its(started, at) || (taken.is_some() && taken == program))
}

/// The reports that were taken for their process, where that is needed to know the process
/// again ([`is_its_still`]): the file, the process, and the program it was.
static TAKEN: Mutex<Vec<(PathBuf, u32, String)>> = Mutex::new(Vec::new());

/// No more of them than this are kept: the oldest go first.
const TAKEN_MOST: usize = 64;

/// Whether the process a report is about runs: the report in `file`, of the process `pid`,
/// written at `at`.
fn runs_its(file: &Path, pid: u32, at: u64) -> bool {
    let started = sessions::started(pid);
    if sessions::START_IS_KEPT {
        return is_its(started, at);
    }
    let program = sessions::program(pid);
    let mut taken = TAKEN.lock().unwrap_or_else(PoisonError::into_inner);
    let before = taken
        .iter()
        .find(|(known, by, _)| known == file && *by == pid)
        .map(|(_, _, program)| program.clone());
    let its = is_its_still(started, at, before.as_deref(), program.as_deref());
    taken.retain(|(known, _, _)| known != file);
    if let (true, Some(program)) = (its, program) {
        if taken.len() >= TAKEN_MOST {
            taken.remove(0);
        }
        taken.push((file.to_owned(), pid, program));
    }
    its
}

/// The reports of the agents that run. What an agent left behind when it
/// ended is removed.
pub(in super::super) fn reports(home: &Path, processes: &Processes) -> Vec<Report> {
    let folder = folder(home);
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
        let file = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let Some(report) = Report::read(&file) else {
            continue;
        };
        // The number may have gone to another process since.
        if processes.contains_key(&report.pid) && runs_its(&report.file, report.pid, report.at) {
            found.push(report);
            continue;
        }
        remove(&folder, &report);
    }
    found
}

/// Removes the report of a process that has ended, and what it named when
/// that is in the same folder.
fn remove(folder: &Path, report: &Report) {
    let old = std::fs::metadata(&report.file)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|at| SystemTime::now().duration_since(at).ok())
        .is_some_and(|age| age > SURELY_OLDER);
    if !old {
        return;
    }
    // What it names is given as where it really is: so is the folder it is compared with.
    let real = folder.canonicalize().ok();
    let named = ["chat", "socket"].map(|field| report.beside(field));
    for file in named.into_iter().flatten() {
        if real.is_some() && file.parent() == real.as_deref() {
            let _ = std::fs::remove_file(file);
        }
    }
    let _ = std::fs::remove_file(&report.file);
}

/// The agent there that reports itself, the outermost. One that an agent with an adapter runs is
/// that agent's business.
fn in_place<'a>(place: &Place, reports: &'a [Report], look: &Look) -> Option<&'a Report> {
    let inside = reports.iter().filter(|report| place.has(report.pid));
    let report = inside.min_by_key(|report| {
        let (behind, depth, _) = look.first(report.pid, place);
        (behind, depth, std::cmp::Reverse(report.at))
    })?;
    (!look.is_of(report.pid, &["claude", "codex"], place)).then_some(report)
}

/// The agent in a pane with this shell that reports itself.
pub(in super::super) fn in_pane(
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
    reports: &[Report],
) -> Option<Report> {
    if reports.is_empty() {
        return None;
    }
    let find = |place: &Place| in_place(place, reports, look);
    let found = look.find(shell?, seen, find, |_| false);
    found.map(|(report, _)| report.clone())
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
