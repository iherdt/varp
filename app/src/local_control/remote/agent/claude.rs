//! Claude Code, as a [`Snapshot`].
//!
//! Where its parts come from:
//!
//! - who and where, and whether it works: Claude Code's record of the running
//!   session (`sessions`);
//! - model, effort and tokens of the last answer: the session's file
//!   (`transcript`);
//! - how full the context is: only the report of the add-on (`addon`), in
//!   which Claude Code says it itself;
//! - the account's limits: that report, and the numbers Claude Code keeps in
//!   its own `.claude.json` (`cachedUsageUtilization`, not documented, so
//!   anything in it may be missing). Only they have a model's own share.
//!
//! A session on another machine is asked for there; see `far`.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::DateTime;
use serde_json::Value;

pub(super) mod act;
mod helpers;
mod read;
pub(super) mod restart;
mod threads;

use super::super::far::{self, Route};
use super::super::keeper::{Look, Seen};
use super::super::sessions::{self, Record};
use super::super::transcript;
use super::super::{OpError, OpResult};
use super::{
    Choice, Choices, Doing, FORMAT_VERSION, Kind, Meter, Model, Session, Snapshot, Source, State,
    addon, millis, now, plain, plan, screen::Screen, which,
};

/// How long the numbers of the account stand before they are read again.
const USAGE_FRESH: Duration = Duration::from_secs(5);

/// How long the answer of another machine stands.
const FAR_FRESH: Duration = Duration::from_secs(15);

/// Two ends of a limit's window this close are the same window.
const SAME_WINDOW: u64 = 10 * 60 * 1000;

const MODELS: [Choice; 4] = [
    Choice {
        id: Cow::Borrowed("fable"),
        name: Cow::Borrowed("Fable"),
    },
    Choice {
        id: Cow::Borrowed("opus"),
        name: Cow::Borrowed("Opus"),
    },
    Choice {
        id: Cow::Borrowed("sonnet"),
        name: Cow::Borrowed("Sonnet"),
    },
    Choice {
        id: Cow::Borrowed("haiku"),
        name: Cow::Borrowed("Haiku"),
    },
];

const EFFORTS: [Choice; 5] = [
    Choice {
        id: Cow::Borrowed("low"),
        name: Cow::Borrowed("Low"),
    },
    Choice {
        id: Cow::Borrowed("medium"),
        name: Cow::Borrowed("Medium"),
    },
    Choice {
        id: Cow::Borrowed("high"),
        name: Cow::Borrowed("High"),
    },
    Choice {
        id: Cow::Borrowed("xhigh"),
        name: Cow::Borrowed("Extra high"),
    },
    Choice {
        id: Cow::Borrowed("max"),
        name: Cow::Borrowed("Max"),
    },
];

/// A running session and what was read of it last.
pub(super) struct Found {
    record: Record,
    place: Place,
    /// The last answer in the session's file.
    last: Option<Value>,
    numbers: Numbers,
    read_at: Option<Instant>,
    /// What says that the pane shows this session: its process here, or for a session of
    /// another machine the name on the screen. `false` for one of another machine that is only
    /// known from before (`which::FarSession::named`).
    named: bool,
    /// For a session of another machine: when that machine last said that it runs.
    confirmed: Option<Instant>,
    /// How many agents of its own it has at work (`helpers`), as counted last.
    helpers: Option<u32>,
}

enum Place {
    Here {
        home: PathBuf,
        file: Option<PathBuf>,
        /// The file's length and time when `last` was read.
        seen: Option<(u64, SystemTime)>,
    },
    Far {
        route: Route,
        /// Looked at before: the first look does not wait for the machine.
        known: bool,
    },
}

/// What the add-on and Claude Code's own file say.
#[derive(Debug, Default)]
struct Numbers {
    /// The report of this session.
    own: Option<Report>,
    /// Those of the others: the limits are the account's.
    others: Vec<Report>,
    usage: Option<Value>,
    /// The names of the models there are.
    models: Vec<String>,
}

/// One report of the add-on.
#[derive(Debug, Clone)]
struct Report {
    at: u64,
    status: Value,
}

impl Report {
    fn parse(text: &str) -> Option<Self> {
        let value = serde_json::from_str::<Value>(text).ok()?;
        Some(Self {
            at: value["at"].as_u64()? * 1000,
            status: value.get("status")?.clone(),
        })
    }

    /// From a file. The status line is drawn again on a timer too, with what
    /// the session knew at its last answer: the numbers are from then.
    fn read(path: &Path) -> Option<Self> {
        let mut report = Self::parse(&std::fs::read_to_string(path).ok()?)?;
        let answered = report.status["transcript_path"]
            .as_str()
            .and_then(|path| std::fs::metadata(path).ok())
            .and_then(|meta| meta.modified().ok());
        if let Some(answered) = answered {
            report.at = report.at.min(millis(answered));
        }
        Some(report)
    }
}

/// What the agent shows. The question the program asks is also its state.
pub(super) fn seen(snapshot: &mut Snapshot, rows: &[String], cols: usize) {
    let screen: Screen = read::screen(rows, cols);
    if screen.question.is_some() {
        snapshot.state = Some(State {
            is: Doing::Asking,
            since: snapshot.state.as_ref().and_then(|state| state.since),
        });
    }
    snapshot.screen = Some(screen);
}

/// The machine that a pane is connected to does not answer: what runs there is not known.
pub(super) struct Silent;

/// The session on the machine the pane is connected to. Which one that is, is asked where it
/// is asked for every pane (`which`): the name on the screen says it, and while a question hides
/// the name, the session the pane showed last stays.
pub(super) fn find_far(
    look: &Look,
    shell: Option<u32>,
    seen: &Seen,
) -> Result<Option<Found>, Silent> {
    match which::runs_far(look, shell, seen, far::sessions) {
        which::Far::Shows(session) => {
            let which::FarSession {
                record,
                route,
                named,
                unseen,
            } = *session;
            let known = false;
            let mut found = found(record, Place::Far { route, known });
            found.named = named;
            found.confirmed = Instant::now().checked_sub(unseen);
            Ok(Some(found))
        }
        which::Far::Nothing => Ok(None),
        which::Far::Silent(_) => Err(Silent),
    }
}

/// A session on this computer.
pub(super) fn here(record: Record) -> Option<Found> {
    let home = dirs::home_dir()?;
    let file = transcript::session_file(&home, &record.session);
    let seen = None;
    Some(found(record, Place::Here { home, file, seen }))
}

/// How many agents of its own a session of this computer has at work, for the list of tabs:
/// counted at most every [`USAGE_FRESH`] for each session. `None` when that is not known, or
/// when it has none.
pub(in super::super) fn helpers_here(record: &Record) -> Option<u32> {
    use std::collections::HashMap;
    use std::sync::{Mutex, PoisonError};

    /// When it was counted, the session's file, and the count.
    type Counted = (Instant, Option<PathBuf>, Option<u32>);
    static KNOWN: Mutex<Option<HashMap<String, Counted>>> = Mutex::new(None);
    const MOST: usize = 2000;

    let before = {
        let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        known
            .as_ref()
            .and_then(|known| known.get(&record.session).cloned())
    };
    if let Some((at, _, count)) = &before {
        if at.elapsed() < USAGE_FRESH {
            return *count;
        }
    }
    // A session has no file before its first message.
    let file = before
        .and_then(|(_, file, _)| file)
        .or_else(|| transcript::session_file(&dirs::home_dir()?, &record.session));
    let count = file
        .as_deref()
        .and_then(|file| helpers::working(file, record.started, SystemTime::now()))
        .filter(|working| *working > 0);
    let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
    let known = known.get_or_insert_with(HashMap::new);
    if known.len() >= MOST {
        known.clear();
    }
    known.insert(record.session.clone(), (Instant::now(), file, count));
    count
}

/// Where Claude Code keeps the plan that the session `session` wrote for its person to look at:
/// `plans/<session id>-drafts/plan-for-review.md` in Claude Code's folder (`~/.claude`, or the
/// one the session was started with). Whether there is one, the file says. `None` for an id that
/// cannot be a part of a file's name.
fn plan_path(home: &Path, config: Option<&Path>, session: &str) -> Option<PathBuf> {
    if !plain(session) {
        return None;
    }
    let folder = match config {
        Some(folder) => folder.to_owned(),
        None => home.join(".claude"),
    };
    let drafts = folder.join("plans").join(format!("{session}-drafts"));
    Some(drafts.join("plan-for-review.md"))
}

/// The plan file of a session of this computer, whether or not it is there.
fn plan_file(record: &Record) -> Option<PathBuf> {
    plan_path(
        &dirs::home_dir()?,
        record.config.as_deref(),
        &record.session,
    )
}

/// When the plan of a session of this computer last changed, for the list of tabs: in
/// milliseconds since 1970, and `None` when it has no plan. One look at the file's record each
/// time, and nothing is read.
pub(in super::super) fn plan_here(record: &Record) -> Option<u64> {
    plan::changed(&plan_file(record)?)
}

fn found(record: Record, place: Place) -> Found {
    Found {
        record,
        place,
        last: None,
        numbers: Numbers::default(),
        read_at: None,
        named: true,
        confirmed: None,
        helpers: None,
    }
}

/// What was found before, brought up to date with a new look at the pane:
/// the same session keeps what was read of it.
pub(super) fn carried_on(before: Found, now: Found) -> Found {
    if before.record.session == now.record.session && before.is_far() == now.is_far() {
        Found {
            record: now.record,
            named: now.named,
            confirmed: now.confirmed,
            ..before
        }
    } else {
        now
    }
}

impl Found {
    pub(super) fn is_far(&self) -> bool {
        matches!(self.place, Place::Far { .. })
    }

    pub(super) fn session(&self) -> &str {
        &self.record.session
    }

    /// Its process, when it runs on this computer.
    pub(super) fn pid_here(&self) -> Option<u32> {
        (!self.is_far()).then_some(self.record.pid)
    }

    /// The file of the plan it wrote for its person to look at, whether or not it is there.
    /// `None` for a session of another machine: its files are not here.
    pub(super) fn plan_file(&self) -> Option<PathBuf> {
        match self.is_far() {
            true => None,
            false => plan_file(&self.record),
        }
    }

    /// The file of its conversation, when it runs on this computer and has one. Not for the
    /// app's own thread.
    fn file_here(&self) -> Option<PathBuf> {
        match &self.place {
            // A session has no file before its first message.
            Place::Here { home, file, .. } => file
                .clone()
                .or_else(|| transcript::session_file(home, &self.record.session)),
            Place::Far { .. } => None,
        }
    }

    /// `agent.threads`: what the agents it started for itself do (`threads`). None for a
    /// session of another machine, which is not asked for them. Not for the app's own thread.
    pub(super) fn threads(&self) -> Vec<Value> {
        self.file_here()
            .map(|file| threads::listed(&file, self.record.started, SystemTime::now()))
            .unwrap_or_default()
    }

    /// `agent.thread`: the conversation of one of its agents, or with `before` an earlier part
    /// of it. Not for the app's own thread.
    pub(super) fn thread(&self, id: &str, before: Option<u64>) -> OpResult {
        let file = self
            .file_here()
            .ok_or_else(|| OpError::not_found("this session has no agent with that id"))?;
        let now = SystemTime::now();
        threads::thread(&file, self.record.started, now, id, before)
    }

    /// A session of another machine that nothing on the screen names now: the pane showed it
    /// before, and may have left it since without leaving the connection.
    pub(super) fn is_kept_only(&self) -> bool {
        self.is_far() && !self.named
    }

    /// For a session of another machine that its machine has not confirmed for a while: for
    /// how many seconds (`which::unseen_said`).
    fn unseen(&self) -> Option<u64> {
        which::unseen_said(self.confirmed?.elapsed())
    }

    /// Its process on this computer has ended: it is gone, or its number has gone to another
    /// process since. (Of another machine's that is not known.)
    pub(super) fn has_ended(&self) -> bool {
        !self.is_far() && sessions::has_ended(&self.record)
    }

    /// Reads what has changed and puts the snapshot together.
    pub(super) fn snapshot(&mut self) -> Option<Snapshot> {
        let id = self.record.session.clone();
        let stale = |at: Option<Instant>, fresh| at.is_none_or(|at| at.elapsed() >= fresh);
        match &mut self.place {
            Place::Here { home, file, seen } => {
                if file.is_none() {
                    // A session has no file before its first message.
                    *file = transcript::session_file(home, &id);
                }
                let size = file
                    .as_deref()
                    .and_then(|file| std::fs::metadata(file).ok())
                    .and_then(|meta| Some((meta.len(), meta.modified().ok()?)));
                if size.is_some() && size != *seen {
                    if let Some(last) = file.as_deref().and_then(transcript::last_answer) {
                        self.last = Some(last);
                    }
                    *seen = size;
                }
                let reports = addon::reports(home);
                self.numbers.own = Report::read(&reports.join(format!("{id}.json")));
                if stale(self.read_at, USAGE_FRESH) {
                    let folder = self.record.config.clone();
                    let folder = folder.unwrap_or_else(|| home.join(".claude"));
                    self.numbers.others = others(&reports, &id, &folder);
                    let config = self.record.config_file(home);
                    self.numbers.usage = usage(&config);
                    self.numbers.models = served_models(&config);
                    self.helpers = file.as_deref().and_then(|file| {
                        helpers::working(file, self.record.started, SystemTime::now())
                    });
                    self.read_at = Some(Instant::now());
                }
            }
            Place::Far { route, known } => {
                if *known && stale(self.read_at, FAR_FRESH) {
                    if let Some((report, usage, models)) = far::numbers(route, &id) {
                        self.numbers.models = models;
                        self.numbers.own = report.as_deref().and_then(Report::parse);
                        self.numbers.usage = usage.as_ref().and_then(account_usage);
                    }
                    self.read_at = Some(Instant::now());
                }
                *known = true;
            }
        }
        let mut snapshot = snapshot(
            &self.record,
            self.is_far(),
            self.last.as_ref(),
            &self.numbers,
            now(),
        );
        snapshot.helpers = self.helpers.filter(|working| *working > 0);
        Some(self.told(snapshot))
    }

    /// The snapshot as a client is told it. For a session whose machine has not said for a
    /// while that it runs, with for how long. Not known is not gone: it stays, and is no longer
    /// said to be at work or to wait.
    fn told(&self, mut snapshot: Snapshot) -> Snapshot {
        if let Some(unseen) = self.unseen() {
            snapshot.unseen = Some(unseen);
            snapshot.state = None;
        }
        snapshot
    }
}

/// The reports of the other sessions in the same folder of Claude Code's (`folder`): each folder
/// is signed in for itself.
fn others(reports: &Path, own: &str, folder: &Path) -> Vec<Report> {
    std::fs::read_dir(reports)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "json")
                && path.file_stem().is_some_and(|stem| stem != own)
        })
        .filter_map(|path| Report::read(&path))
        .filter(|report| {
            let file = report.status["transcript_path"].as_str();
            file.is_none_or(|file| Path::new(file).starts_with(folder))
        })
        .collect()
}

fn usage(file: &Path) -> Option<Value> {
    account_usage(&serde_json::from_slice(&std::fs::read(file).ok()?).ok()?)
}

/// The saved numbers, unless they are another account's.
fn account_usage(config: &Value) -> Option<Value> {
    let usage = config.get("cachedUsageUtilization")?;
    let now = config["oauthAccount"]["accountUuid"].as_str();
    let then = usage["accountUuid"].as_str();
    (now.is_none() || then.is_none() || now == then).then(|| usage.clone())
}

/// One reading of one limit.
#[derive(Debug, Clone)]
struct Reading {
    id: String,
    label: String,
    percent: f64,
    resets_at: u64,
    at: u64,
    source: Source,
}

const FIVE_HOURS: (&str, &str) = ("five_hour", "5 hours");
const WEEK: (&str, &str) = ("week", "7 days");

fn reading((id, label): (&str, &str), percent: &Value, resets_at: Option<u64>) -> Option<Reading> {
    Some(Reading {
        id: id.to_owned(),
        label: label.to_owned(),
        percent: percent.as_f64()?,
        resets_at: resets_at?,
        at: 0,
        source: Source::Saved,
    })
}

/// A percentage as it is, where Claude Code also keeps it rounded up.
fn precise<'a>(limit: &'a Value, key: &str) -> &'a Value {
    limit
        .get(format!("{key}_precise"))
        .filter(|precise| precise.is_number())
        .unwrap_or(&limit[key])
}

fn saved_readings(usage: &Value) -> Vec<Reading> {
    let time = |value: &Value| {
        let time = DateTime::parse_from_rfc3339(value.as_str()?).ok()?;
        u64::try_from(time.timestamp_millis()).ok()
    };
    let at = usage["fetchedAtMs"].as_u64().unwrap_or_default();
    let all = &usage["utilization"];
    let mut found: Vec<Reading> = [(FIVE_HOURS, "five_hour"), (WEEK, "seven_day")]
        .into_iter()
        .filter_map(|(what, key)| {
            let limit = &all[key];
            let percent = precise(limit, "utilization");
            reading(what, percent, time(&limit["resets_at"]))
        })
        .collect();
    for limit in all["limits"].as_array().into_iter().flatten() {
        let Some(name) = limit["scope"]["model"]["display_name"].as_str() else {
            continue;
        };
        if limit["kind"] == "weekly_scoped" {
            let id = format!("{}:{}", WEEK.0, name.to_lowercase());
            found.extend(reading(
                (&id, name),
                precise(limit, "percent"),
                time(&limit["resets_at"]),
            ));
        }
    }
    for reading in &mut found {
        reading.at = at;
    }
    found
}

fn reported_readings(report: &Report) -> Vec<Reading> {
    let limits = &report.status["rate_limits"];
    [(FIVE_HOURS, "five_hour"), (WEEK, "seven_day")]
        .into_iter()
        .filter_map(|(what, key)| {
            let limit = &limits[key];
            let resets_at = limit["resets_at"].as_u64().map(|at| at * 1000);
            let reading = reading(what, &limit["used_percentage"], resets_at)?;
            Some(Reading {
                at: report.at,
                source: Source::Reported,
                ..reading
            })
        })
        .collect()
}

/// The limits of the account the session works with. A session only knows them
/// as of its own last answer, so the sessions and the saved numbers differ:
/// within one window a level only rises, the highest is the latest. A window
/// that is over says nothing any more.
///
/// Several accounts can be at work at once: a session may keep the one it was
/// signed in with after Claude Code is signed in with another. No report names
/// its account, but the week of each ends at a time of its own. Whose limits
/// count is said by the session's own answers since it was started (`started`),
/// else by the saved numbers (the account Claude Code is signed in with now),
/// else by the latest report. Whatever has another week is left out.
fn limits(numbers: &Numbers, started: u64, now: u64) -> Vec<Meter> {
    let saved = numbers
        .usage
        .as_ref()
        .map(saved_readings)
        .unwrap_or_default();
    let own = numbers
        .own
        .as_ref()
        .map(reported_readings)
        .unwrap_or_default();
    let mut others: Vec<&Report> = numbers.others.iter().collect();
    others.sort_by_key(|report| std::cmp::Reverse(report.at));
    let week_of = |readings: &[Reading]| {
        let mut weeks = readings.iter().filter(|reading| reading.id == WEEK.0);
        weeks
            .find(|week| week.resets_at > now)
            .map(|week| week.resets_at)
    };
    let answered = numbers
        .own
        .as_ref()
        .is_some_and(|report| report.at >= started);
    let others = others.into_iter().map(reported_readings);
    let sources: Vec<Vec<Reading>> = if answered {
        [own, saved].into_iter().chain(others).collect()
    } else {
        [saved, own].into_iter().chain(others).collect()
    };
    let week = sources.iter().find_map(|readings| week_of(readings));
    let mut all: Vec<Reading> = sources
        .into_iter()
        .enumerate()
        .filter(|(place, readings)| match (week, week_of(readings)) {
            (Some(week), Some(its)) => week.abs_diff(its) < SAME_WINDOW,
            // Its week is over, or it never said one: only the session itself is known to be right.
            (Some(_), None) => answered && *place == 0,
            (None, _) => true,
        })
        .flat_map(|(_, readings)| readings)
        .collect();
    all.retain(|reading| reading.resets_at > now);

    let mut ids: Vec<&str> = vec![FIVE_HOURS.0, WEEK.0];
    for reading in &all {
        if !ids.contains(&reading.id.as_str()) {
            ids.push(&reading.id);
        }
    }
    ids.into_iter()
        .filter_map(|id| {
            let of_it: Vec<&Reading> = all.iter().filter(|reading| reading.id == id).collect();
            let window = of_it.first()?.resets_at;
            let same: Vec<&&Reading> = of_it
                .iter()
                .filter(|reading| reading.resets_at.abs_diff(window) < SAME_WINDOW)
                .collect();
            let latest = same.iter().max_by_key(|reading| reading.at)?;
            let percent = same
                .iter()
                .map(|reading| reading.percent)
                .fold(0.0, f64::max);
            Some(Meter {
                id: id.to_owned(),
                label: latest.label.clone(),
                percent: whole(percent),
                used: None,
                size: None,
                resets_at: Some(window),
                source: latest.source,
                at: latest.at,
            })
        })
        .collect()
}

fn whole(percent: f64) -> u8 {
    percent.round().clamp(0.0, 100.0) as u8
}

/// How much of the month's spending limit is used, while this session draws from it: extra usage
/// is switched on, and a limit that counts for the session is used up. Not before, and not once
/// that limit has started over, although something was spent in this month.
fn extra_usage(numbers: &Numbers, limits: &[Meter], model: Option<&str>) -> Option<Meter> {
    let usage = numbers.usage.as_ref()?;
    // The saved numbers can be another account's than the session's.
    let ends = |id: &str, at: u64| {
        let mut same = limits.iter().filter(|limit| limit.id == id);
        same.any(|limit| {
            limit
                .resets_at
                .is_some_and(|ends| ends.abs_diff(at) < SAME_WINDOW)
        })
    };
    let mut saved = saved_readings(usage).into_iter();
    if !saved.any(|reading| reading.id == WEEK.0 && ends(WEEK.0, reading.resets_at)) {
        return None;
    }
    let extra = &usage["utilization"]["extra_usage"];
    let used_up = limits.iter().any(|limit| {
        let counts = match limit.id.strip_prefix("week:") {
            // One model's share is no matter for a session with another one.
            Some(of) => model.is_some_and(|model| model.to_lowercase().contains(of)),
            None => true,
        };
        counts && limit.percent >= 100
    });
    let draws = used_up
        && extra["is_enabled"] == true
        && extra["used_credits"]
            .as_f64()
            .is_some_and(|used| used > 0.0);
    draws.then_some(())?;
    Some(Meter {
        id: "extra".to_owned(),
        label: "Extra usage".to_owned(),
        percent: whole(extra["utilization"].as_f64()?),
        used: None,
        size: None,
        resets_at: None,
        source: Source::Saved,
        at: usage["fetchedAtMs"].as_u64().unwrap_or_default(),
    })
}

fn context(report: &Report) -> Option<Meter> {
    let window = &report.status["context_window"];
    Some(Meter {
        id: "context".to_owned(),
        label: "Context".to_owned(),
        percent: whole(window["used_percentage"].as_f64()?),
        used: window["total_input_tokens"].as_u64(),
        size: window["context_window_size"].as_u64(),
        resets_at: None,
        source: Source::Reported,
        at: report.at,
    })
}

/// "claude-opus-5-5" is "Opus 5.5". `None` for a model that is not
/// Anthropic's.
fn model_name(id: &str) -> Option<String> {
    let id = id.split('[').next().unwrap_or(id);
    let mut parts = id.strip_prefix("claude-")?.split('-');
    let family = parts.next().filter(|family| !family.is_empty())?;
    let version: Vec<&str> = parts
        .take_while(|part| part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    // By characters, not bytes: a model id is text from a file and may be anything.
    let mut letters = family.chars();
    let mut name = letters.next()?.to_uppercase().collect::<String>() + letters.as_str();
    if !version.is_empty() {
        name.push(' ');
        name.push_str(&version.join("."));
    }
    Some(name)
}

/// The names of the models there are, from Claude Code's own file: it keeps
/// what each costs, as Anthropic tells it, so a new one is there by itself.
/// (Not documented; without it the short names are offered.)
fn served_models(config: &Path) -> Vec<String> {
    std::fs::read(config)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|config| {
            let models = config["additionalModelCostsCache"].as_object()?;
            Some(models.keys().cloned().collect())
        })
        .unwrap_or_default()
}

/// What can be picked, the newest first: by its full name, which means the
/// same model whatever version of Claude Code runs in the session. A short
/// name ("opus") means the newest that version knew.
fn models(served: &[String]) -> Vec<Choice> {
    let mut found: Vec<(Vec<u32>, Choice)> = served
        .iter()
        .filter(|id| id.len() <= 100)
        .filter_map(|id| {
            let name = model_name(id)?;
            let version = name
                .split_once(' ')?
                .1
                .split('.')
                .map(|part| part.parse().ok())
                .collect::<Option<Vec<u32>>>()?;
            Some((
                version,
                Choice {
                    id: id.clone().into(),
                    name: name.into(),
                },
            ))
        })
        .collect();
    if found.is_empty() {
        return MODELS.to_vec();
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    found.into_iter().map(|(_, choice)| choice).collect()
}

fn snapshot(
    record: &Record,
    far: bool,
    last: Option<&Value>,
    numbers: &Numbers,
    now: u64,
) -> Snapshot {
    let text = |value: &Value| {
        value
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let own = numbers.own.as_ref().map(|report| &report.status);
    // The report has a pick at once, the session's file with the next answer.
    let model = own
        .and_then(|status| text(&status["model"]["id"]))
        .or_else(|| last.and_then(|last| text(&last["model"])))
        .map(|id| Model {
            name: own
                .filter(|status| status["model"]["id"] == id.as_str())
                .and_then(|status| text(&status["model"]["display_name"]))
                .or_else(|| model_name(&id))
                .unwrap_or_else(|| id.clone()),
            id,
        });
    let effort = own
        .and_then(|status| text(&status["effort"]["level"]))
        .or_else(|| last.and_then(|last| text(&last["effort"])));
    // A model of one's own: the account's limits do not count it, and Claude
    // Code would keep a pick among Anthropic's models for all sessions.
    let anthropic = model
        .as_ref()
        .is_none_or(|model| model_name(&model.id).is_some());

    let tokens = last
        .and_then(|last| last["tokens"].as_u64())
        .filter(|tokens| *tokens > 0);
    let mut meters: Vec<Meter> = numbers
        .own
        .as_ref()
        .and_then(context)
        // Claude Code says 0 for a conversation that was taken up again,
        // until its next answer.
        .filter(|meter| meter.used != Some(0) || tokens.is_none())
        .into_iter()
        .collect();
    if anthropic {
        let limits = limits(numbers, record.started, now);
        let name = model.as_ref().map(|model| model.name.as_str());
        // Right behind the context: a phone has room for the first few only.
        meters.extend(extra_usage(numbers, &limits, name));
        meters.extend(limits);
    }
    let is = match record.status.as_str() {
        "busy" => Some(Doing::Working),
        "idle" => Some(Doing::Idle),
        "waiting" => Some(Doing::Asking),
        _ => None,
    };
    let mut can = vec![
        "message",
        "interrupt",
        "commands",
        "connectors",
        "rewind",
        "effort",
        "restart",
    ];
    // Its supervisor keeps such a session running, and takes it to a new version by itself.
    if record.job.is_some() {
        can.retain(|word| *word != "restart");
    }
    if anthropic {
        can.push("model");
        can.push("ultracode");
    }
    Snapshot {
        v: FORMAT_VERSION,
        agent: Kind {
            id: "claude".into(),
            name: "Claude Code".into(),
        },
        session: Session {
            id: record.session.clone(),
            name: record.name.clone(),
            cwd: record.cwd.clone(),
            far,
            run: Some(record.pid),
        },
        state: is.map(|is| State {
            is,
            since: (record.updated > 0).then_some(record.updated),
        }),
        model,
        effort,
        tokens: tokens
            .or_else(|| own.and_then(|own| own["context_window"]["total_input_tokens"].as_u64())),
        meters,
        can,
        screen: None,
        unseen: None,
        helpers: None,
        choices: Choices {
            models: if anthropic {
                models(&numbers.models)
            } else {
                Vec::new()
            },
            efforts: EFFORTS.to_vec(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_models_there_are() {
        let ids = [
            "claude-fable-5-2",
            "claude-haiku-4-5-20251001",
            "claude-opus-5",
            "claude-opus-5-6",
            "gpt-9",
            "claude-x",
        ];
        let found = models(&ids.map(str::to_owned));
        let pairs: Vec<(&str, &str)> = found.iter().map(|c| (&*c.id, &*c.name)).collect();
        assert_eq!(
            pairs,
            [
                ("claude-opus-5-6", "Opus 5.6"),
                ("claude-fable-5-2", "Fable 5.2"),
                ("claude-opus-5", "Opus 5"),
                ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ]
        );
        assert_eq!(models(&[]), MODELS.to_vec());
    }

    const NOW: u64 = 1_797_500_000_000;
    const HOUR: u64 = 3_600_000;

    fn record() -> Record {
        sessions::record(&json!({
            "pid": 1, "sessionId": "11111111-2222", "name": "FERN", "cwd": "/x",
            "status": "busy", "statusUpdatedAt": NOW - 5,
        }))
        .unwrap()
    }

    fn iso(at: u64) -> String {
        DateTime::from_timestamp_millis(at as i64)
            .unwrap()
            .to_rfc3339()
    }

    #[test]
    fn where_the_plan_of_a_session_is() {
        let home = Path::new("/home/fern");
        assert_eq!(
            plan_path(home, None, "11111111-2222").unwrap(),
            Path::new("/home/fern/.claude/plans/11111111-2222-drafts/plan-for-review.md")
        );
        // A session that was started with another folder of Claude Code's has it there.
        assert_eq!(
            plan_path(home, Some(Path::new("/home/fern/maple")), "11111111-2222").unwrap(),
            Path::new("/home/fern/maple/plans/11111111-2222-drafts/plan-for-review.md")
        );
        // No path is made from an id that is more than a part of a name.
        for id in ["", "..", "../ash", "ash/pine", "ash.pine"] {
            assert_eq!(plan_path(home, None, id), None, "{id}");
        }
    }

    #[test]
    fn the_list_of_sessions_says_when_a_plan_changed() {
        let folder = tempfile::tempdir().unwrap();
        let mut record = record();
        record.config = Some(folder.path().to_owned());
        assert_eq!(plan_here(&record), None);
        let drafts = folder.path().join("plans/11111111-2222-drafts");
        std::fs::create_dir_all(&drafts).unwrap();
        // The folder alone is no plan.
        assert_eq!(plan_here(&record), None);
        std::fs::write(drafts.join("plan-for-review.md"), "# Plant the fern\n").unwrap();
        assert!(plan_here(&record).is_some_and(|changed| changed > 0));
        // Another session has none.
        record.session = "33333333-4444".to_owned();
        assert_eq!(plan_here(&record), None);
    }

    fn report(at: u64, week: u64, resets_at: u64) -> Report {
        Report {
            at,
            status: json!({
                "model": {"id": "claude-fable-5-2", "display_name": "Fable 5.2"},
                "effort": {"level": "high"},
                "context_window": {"used_percentage": 37, "total_input_tokens": 370_000, "context_window_size": 1_000_000},
                "rate_limits": {"seven_day": {"used_percentage": week, "resets_at": resets_at / 1000}},
            }),
        }
    }

    fn saved(week: u64, fable: u64, resets_at: u64) -> Value {
        json!({
            "fetchedAtMs": NOW - 1000,
            "utilization": {
                "five_hour": null,
                "seven_day": {"utilization": week + 1, "utilization_precise": week as f64 + 0.2, "resets_at": iso(resets_at)},
                "limits": [
                    {"kind": "weekly_all", "percent": week, "resets_at": iso(resets_at), "scope": null},
                    {"kind": "weekly_scoped", "percent": fable, "resets_at": iso(resets_at),
                     "scope": {"model": {"id": null, "display_name": "Fable"}}},
                ],
            },
        })
    }

    fn levels(snapshot: &Snapshot) -> Vec<(&str, u8)> {
        snapshot
            .meters
            .iter()
            .map(|meter| (meter.label.as_str(), meter.percent))
            .collect()
    }

    #[test]
    fn context_then_the_limits() {
        let end = NOW + 100 * HOUR;
        let numbers = Numbers {
            models: Vec::new(),
            own: Some(report(NOW - 50 * HOUR, 12, end)),
            others: vec![report(NOW - HOUR, 23, end + 30_000)],
            usage: Some(saved(24, 45, end)),
        };
        let found = snapshot(&record(), false, None, &numbers, NOW);
        assert_eq!(
            levels(&found),
            [("Context", 37), ("7 days", 24), ("Fable", 45)]
        );
        assert_eq!(found.model.as_ref().unwrap().name, "Fable 5.2");
        assert_eq!(found.effort.as_deref(), Some("high"));
        assert_eq!(found.meters[1].at, NOW - 1000);
        let sent = serde_json::to_value(&found).unwrap();
        assert_eq!(sent["state"], json!({"is": "working", "since": NOW - 5}));
        assert_eq!(sent["meters"][0]["source"], "reported");
        assert_eq!(sent["meters"][2]["id"], "week:fable");
        assert!(sent["meters"][0].get("resets_at").is_none());
    }

    #[test]
    fn nothing_is_made_up_without_the_add_on() {
        let last = json!({"model": "claude-opus-5-5", "effort": "max", "tokens": 214_000});
        let found = snapshot(&record(), false, Some(&last), &Numbers::default(), NOW);
        assert!(found.meters.is_empty());
        assert_eq!(found.tokens, Some(214_000));
        assert_eq!(found.model.unwrap().name, "Opus 5.5");
        assert_eq!(found.effort.as_deref(), Some("max"));
    }

    /// The share of the month's spending limit, only while the session draws from it.
    #[test]
    fn extra_usage_shows_once_a_limit_is_used_up() {
        let end = NOW + 100 * HOUR;
        let found = |week: u64, fable: u64, end: u64, extra: Value| {
            let mut usage = saved(week, fable, end);
            usage["utilization"]["extra_usage"] = extra;
            let numbers = Numbers {
                models: Vec::new(),
                own: Some(report(NOW - HOUR, week.min(100), end)),
                others: Vec::new(),
                usage: Some(usage),
            };
            let found = snapshot(&record(), false, None, &numbers, NOW);
            let mut meters = found.meters.iter();
            let at = meters.position(|meter| meter.id == "extra");
            at.map(|at| (at, found.meters[at].percent))
        };
        let on = json!({"is_enabled": true, "monthly_limit": 2000, "used_credits": 1801, "utilization": 90.05});
        assert_eq!(found(100, 45, end, on.clone()), Some((1, 90)));
        assert_eq!(
            found(97, 45, end, on.clone()),
            None,
            "the plan still covers it"
        );
        assert_eq!(
            found(60, 100, end, on.clone()),
            Some((1, 90)),
            "its own model's share"
        );
        assert_eq!(
            found(100, 100, NOW - HOUR, on),
            None,
            "the week has started over"
        );
        let off = json!({"is_enabled": false, "used_credits": 1801, "utilization": 90.05});
        assert_eq!(found(100, 45, end, off), None);
        let unused = json!({"is_enabled": true, "used_credits": 0, "utilization": 0});
        assert_eq!(found(100, 45, end, unused), None);
        assert_eq!(found(100, 45, end, Value::Null), None);
    }

    /// The month's spending limit is the one of the account that is signed in now.
    #[test]
    fn extra_usage_of_another_account_does_not_show() {
        let end = NOW + 100 * HOUR;
        let mut usage = saved(100, 100, end);
        usage["utilization"]["extra_usage"] =
            json!({"is_enabled": true, "used_credits": 1801, "utilization": 90.05});
        let shown = |own_week_ends: u64| {
            let numbers = Numbers {
                models: Vec::new(),
                own: Some(report(NOW - HOUR, 100, own_week_ends)),
                others: Vec::new(),
                usage: Some(usage.clone()),
            };
            let found = snapshot(&record(), false, None, &numbers, NOW);
            found.meters.iter().any(|meter| meter.id == "extra")
        };
        assert!(shown(end));
        assert!(!shown(end + 58 * HOUR));
    }

    #[test]
    fn other_sessions_count_when_they_share_the_folder() {
        let folder = tempfile::tempdir().unwrap();
        for (id, home) in [
            ("1", "/home/fern/.claude"),
            ("2", "/home/fern/maple"),
            ("3", "/home/fern/.claude"),
        ] {
            let status = json!({"transcript_path": format!("{home}/projects/x/{id}.jsonl")});
            let text = json!({"at": 5, "status": status}).to_string();
            std::fs::write(folder.path().join(format!("{id}.json")), text).unwrap();
        }
        let of = |home: &str| others(folder.path(), "1", Path::new(home)).len();
        assert_eq!(of("/home/fern/.claude"), 1);
        assert_eq!(of("/home/fern/maple"), 1);
        assert_eq!(of("/home/fern/ash"), 0);
    }

    #[test]
    fn a_window_that_is_over_is_left_out() {
        let numbers = Numbers {
            models: Vec::new(),
            own: Some(report(NOW - 90 * HOUR, 98, NOW - HOUR)),
            others: vec![report(NOW - HOUR / 2, 2, NOW + 160 * HOUR)],
            usage: Some(saved(99, 99, NOW - HOUR)),
        };
        let found = snapshot(&record(), false, None, &numbers, NOW);
        assert_eq!(levels(&found), [("Context", 37), ("7 days", 2)]);
    }

    /// Signed in with another account for a while: its sessions still report a limit of five
    /// hours, which this account does not have.
    #[test]
    fn a_limit_only_another_account_has_is_not_shown() {
        let end = NOW + 100 * HOUR;
        let five_hours = |mut report: Report, percent: u64| {
            report.status["rate_limits"]["five_hour"] =
                json!({"used_percentage": percent, "resets_at": (NOW + 4 * HOUR) / 1000});
            report
        };
        let other = || five_hours(report(NOW - 10, 1, end + 58 * HOUR), 4);
        let started = NOW - 2 * HOUR;
        let shown = |own: Option<Report>, others: Vec<Report>, usage: Option<Value>| {
            let numbers = Numbers {
                models: Vec::new(),
                own,
                others,
                usage,
            };
            let limits = limits(&numbers, started, NOW);
            let levels = limits.iter().map(|limit| (limit.id.clone(), limit.percent));
            levels.collect::<Vec<_>>()
        };
        let week = |percent: u8| ("week".to_owned(), percent);
        let five = |percent: u8| ("five_hour".to_owned(), percent);

        // Known by this session, by the saved numbers, and by the latest report.
        let own = report(NOW - HOUR, 60, end);
        assert_eq!(shown(Some(own.clone()), vec![other()], None), [week(60)]);
        let saved = saved(66, 100, end);
        let fable = ("week:fable".to_owned(), 100);
        assert_eq!(
            shown(None, vec![other()], Some(saved.clone())),
            [week(66), fable.clone()]
        );
        // This session still works with the other account: it shows that one's limits.
        assert_eq!(
            shown(Some(other()), vec![own.clone()], Some(saved.clone())),
            [five(4), week(1)]
        );
        // Started again since: until its next answer, the account that is signed in now.
        let mut before = other();
        before.at = started - 1;
        assert_eq!(shown(Some(before), vec![], Some(saved)), [week(66), fable]);
        let latest = report(NOW - 5, 66, end);
        assert_eq!(shown(None, vec![other(), latest], None), [week(66)]);

        // Another session of the same account does say it.
        let same = five_hours(report(NOW - 10, 62, end), 7);
        assert_eq!(shown(Some(own), vec![same], None), [five(7), week(62)]);
        // Without a week to go by, what this session says stands.
        let mut no_week = other();
        no_week.status["rate_limits"]["seven_day"] = Value::Null;
        assert_eq!(shown(Some(no_week), vec![], None), [five(4)]);
    }

    #[test]
    fn another_accounts_numbers_do_not_count() {
        let end = NOW + 100 * HOUR;
        // A session that still reports for the account used before.
        let numbers = Numbers {
            models: Vec::new(),
            own: None,
            others: vec![report(NOW, 80, end + 20 * HOUR)],
            usage: Some(saved(5, 6, end)),
        };
        assert_eq!(limits(&numbers, 0, NOW)[0].percent, 5);
        let mut config = json!({
            "oauthAccount": {"accountUuid": "b"},
            "cachedUsageUtilization": saved(5, 6, end),
        });
        assert!(account_usage(&config).is_some());
        config["cachedUsageUtilization"]["accountUuid"] = json!("a");
        assert!(account_usage(&config).is_none());
    }

    #[test]
    fn a_model_of_ones_own_has_no_limits_and_no_choice() {
        let mut own = report(NOW, 20, NOW + HOUR);
        own.status["model"] = json!({"id": "qwen4-local", "display_name": "qwen4-local"});
        let numbers = Numbers {
            models: Vec::new(),
            own: Some(own),
            others: Vec::new(),
            usage: Some(saved(24, 45, NOW + HOUR)),
        };
        let found = snapshot(&record(), false, None, &numbers, NOW);
        assert_eq!(levels(&found), [("Context", 37)]);
        assert!(found.choices.models.is_empty() && !found.can.contains(&"model"));
        assert_eq!(found.model.unwrap().name, "qwen4-local");
    }

    #[test]
    fn a_conversation_taken_up_again_is_not_empty() {
        let mut own = report(NOW, 12, NOW + HOUR);
        own.status["context_window"]["used_percentage"] = json!(0);
        own.status["context_window"]["total_input_tokens"] = json!(0);
        let numbers = Numbers {
            models: Vec::new(),
            own: Some(own),
            ..Numbers::default()
        };
        let last = json!({"tokens": 226_266});
        let found = snapshot(&record(), false, Some(&last), &numbers, NOW);
        assert_eq!(levels(&found), [("7 days", 12)]);
        assert_eq!(found.tokens, Some(226_266));
        // A new one is.
        let found = snapshot(&record(), false, None, &numbers, NOW);
        assert_eq!(levels(&found), [("Context", 0), ("7 days", 12)]);
    }

    /// By hand: what is said about every session that runs on this Mac.
    /// `cargo test -p warp --lib -- --ignored --nocapture running_sessions`
    #[test]
    #[ignore = "reads this Mac's own sessions"]
    fn running_sessions() {
        let home = dirs::home_dir().unwrap();
        let look = Look::here().unwrap();
        let processes = &look.processes;
        for record in look.records.iter().cloned() {
            if !processes.contains_key(&record.pid) {
                continue;
            }
            let mut found = Found {
                place: Place::Here {
                    home: home.clone(),
                    file: None,
                    seen: None,
                },
                record,
                last: None,
                numbers: Numbers::default(),
                read_at: None,
                named: true,
                confirmed: None,
                helpers: None,
            };
            let started = Instant::now();
            let snapshot = found.snapshot().unwrap();
            println!(
                "{:24} {:?} {:?} {:?} {:?} {:?} {:?}",
                snapshot.session.name,
                snapshot.state.as_ref().map(|state| state.is),
                snapshot.model.as_ref().map(|model| model.name.as_str()),
                snapshot.effort,
                snapshot.tokens,
                levels(&snapshot),
                started.elapsed(),
            );
        }
    }

    /// A session of another machine that its machine has not confirmed for a while stays, with
    /// for how long, and is no longer said to be at work.
    #[test]
    fn a_far_session_that_is_not_confirmed_says_so() {
        let told = |ago: u64| {
            let found = Found {
                place: Place::Far {
                    route: Route(vec!["me@mini".to_owned()]),
                    known: true,
                },
                record: record(),
                last: None,
                numbers: Numbers::default(),
                read_at: None,
                named: false,
                confirmed: Instant::now().checked_sub(Duration::from_secs(ago)),
                helpers: None,
            };
            assert!(found.confirmed.is_some(), "this machine runs for longer");
            found.told(snapshot(&found.record, true, None, &found.numbers, NOW))
        };
        // Its machine said a minute ago that it runs: as ever, and nothing more is told.
        let fresh = serde_json::to_value(told(60)).unwrap();
        assert_eq!(fresh.get("unseen"), None);
        assert!(fresh.get("state").is_some());
        // Not for more than three minutes: it stays, and nobody knows what it does.
        let old = serde_json::to_value(told(200)).unwrap();
        assert_eq!(old["unseen"], 180);
        assert_eq!(old.get("state"), None);
        assert_eq!(old["session"], fresh["session"]);
    }

    #[test]
    fn names_of_models() {
        assert_eq!(
            model_name("claude-fable-5-2[1m]").as_deref(),
            Some("Fable 5.2")
        );
        assert_eq!(
            model_name("claude-haiku-4-5-20251001").as_deref(),
            Some("Haiku 4.5")
        );
        assert_eq!(model_name("claude-opus-5").as_deref(), Some("Opus 5"));
        assert_eq!(model_name("qwen4-local"), None);
        assert_eq!(model_name("claude-"), None);
    }
}
