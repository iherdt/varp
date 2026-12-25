//! Live Activities: a phone that sent a session a message shows it on its Lock
//! Screen and in the Dynamic Island while the agent works, and is told when
//! the agent asks or has finished.
//!
//! The phone starts the activity itself, with the session's name and
//! everything else it shows. It hands this Mac an address under which the
//! relay reaches that one activity (`push.activity`). From then on the
//! session is looked at with the others, and a change of what it does is
//! told: the phase alone ("working", "asking", "done", "stopped") and since
//! when. Nothing else goes to the relay, which can read this much: an
//! activity's update cannot be sealed, as iOS shows it without the app.
//!
//! The phone knows only what the relay took ([`came`]). What it did not take,
//! because it was not reached, is told at a later look, for as long as it is so.
//!
//! Activities are kept in memory only: they last hours, not days, and the
//! phone ends one it finds finished when it is opened.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{Value, json};

use super::super::far::{self, Route};
use super::Why;
use super::devices;
use super::progress::{Progress, Shown};
use super::seal;
use super::watch::{Doing, OWED_MOST, pause};
use super::words::Source;

/// How many activities this Mac keeps at most, for all phones together.
const MOST: usize = 16;

/// A session idle for this many looks in a row has finished: an agent that
/// goes on with the next step is idle for a moment in between.
const IDLE_LOOKS: u8 = 2;

/// A session missing from this many looks in a row has gone away: a pane that
/// is being drawn anew does not show its name for a moment.
const MISSING_LOOKS: u8 = 3;

/// An activity whose session never started working is ended after this long
/// (milliseconds): the message did not get through, or the agent did nothing.
const NEVER_STARTED: u64 = 120_000;

const RELAY_ANSWERS: Duration = Duration::from_secs(20);

/// What was handed to the relay has come to an end after this long in any case (milliseconds):
/// longer than [`RELAY_ANSWERS`].
const UNDER_WAY: u64 = 30_000;

/// An activity whose end was taken is known for this much longer (milliseconds): the notification
/// about the same end is due a moment later, and is not needed then ([`covers`]).
const ENDED_KEPT: u64 = 300_000;

/// What the activity shows besides its phase is told again at most this
/// often (milliseconds): iOS takes only so many updates.
const SHOWN_EVERY: u64 = 12_000;

/// A session as the watch sees it.
pub(super) struct Seen {
    pub id: String,
    pub doing: Option<Doing>,
    pub words: Source,
    /// A session of another machine that a pane here shows: the road there
    /// and the session's name. Its conversation is followed over that road.
    pub far: Option<(Route, String)>,
}

/// A far conversation that did not open is tried again after this long
/// (milliseconds): every try logs in there.
const FAR_AGAIN: u64 = 60_000;

/// While the agent asks and the question is not shown yet, what is shown is told
/// again this soon (milliseconds): the question is what the answer buttons need.
const QUESTION_SOON: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Working,
    Asking,
    Done,
    Stopped,
}

impl Phase {
    fn of(word: &str) -> Option<Self> {
        [Self::Working, Self::Asking, Self::Done, Self::Stopped]
            .into_iter()
            .find(|phase| phase.word() == word)
    }

    fn word(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Asking => "asking",
            Self::Done => "done",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug)]
pub(super) struct Activity {
    pub device: String,
    /// The session's id (the agent's own).
    pub session: String,
    pub relay: String,
    pub address: String,
    /// Milliseconds.
    pub expires: u64,
    pub since: u64,
    /// What the phone was told last: the relay took it.
    told: Phase,
    /// The agent has worked since: the next question is another one than the phone was told of.
    answered: bool,
    /// What the phone is still to be told: the relay has not taken it yet.
    owed: Option<Owed>,
    /// Until when something for it may be on its way to the relay. It is told nothing more
    /// meanwhile, so that what is told first arrives first.
    under_way: u64,
    worked: bool,
    idle: u8,
    /// Looks in a row that did not find the session.
    missing: u8,
    /// The phone's key for this Mac, which what is shown is sealed with. Without
    /// one only the phase is told.
    key: Option<Vec<u8>>,
    /// The phone's name for this Mac.
    name: String,
    progress: Option<Progress>,
    /// What the phone was told last besides the phase.
    shown: Option<Shown>,
    shown_at: u64,
    /// When the relay took its end. An activity that ended stays until then.
    ended: Option<u64>,
    /// The copy of a far session's conversation, while the activity lasts.
    feed: Option<far::Feed>,
    /// When opening that copy last failed.
    far_failed: u64,
    /// The key of the paired phone that handed it over: removing that phone ends it.
    phone: Option<String>,
}

/// A phase that a phone is still to be told.
#[derive(Debug, Clone, Copy)]
struct Owed {
    phase: Phase,
    /// Since when it is so, and before when it is not tried again (milliseconds).
    since: u64,
    next: u64,
}

/// What is to be told to one activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tell {
    pub relay: String,
    pub address: String,
    pub end: bool,
    pub phase: Phase,
    pub alert: bool,
    /// Since when it is so (milliseconds).
    pub at: u64,
    /// What is shown, sealed, and as it is.
    pub data: Option<String>,
    shown: Option<Shown>,
}

static ACTIVITIES: Mutex<Vec<Activity>> = Mutex::new(Vec::new());

/// The activities, as kept in ~/.varp/push-activities.json: a restart of the app (an update)
/// goes on telling the ones the phone still shows.
fn activities() -> std::sync::MutexGuard<'static, Vec<Activity>> {
    static LOADED: std::sync::Once = std::sync::Once::new();
    let mut all = ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner);
    LOADED.call_once(|| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_millis() as u64)
            .unwrap_or_default();
        all.extend(kept().into_iter().filter(|activity| activity.expires > now));
        if !all.is_empty() {
            trace(format!("back with {} kept", all.len()));
        }
    });
    all
}

fn kept_file() -> Option<std::path::PathBuf> {
    // Tests keep nothing: the file is the app's.
    if cfg!(test) {
        return None;
    }
    Some(dirs::home_dir()?.join(".varp").join("push-activities.json"))
}

fn kept() -> Vec<Activity> {
    let Some(text) = kept_file().and_then(|file| std::fs::read_to_string(file).ok()) else {
        return Vec::new();
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let text = |name: &str| item[name].as_str().map(str::to_owned);
            Some(Activity {
                device: text("device")?,
                session: text("session")?,
                relay: text("relay")?,
                address: text("address")?,
                expires: item["expires"].as_u64()?,
                since: item["since"].as_u64()?,
                told: Phase::of(item["told"].as_str()?)?,
                answered: false,
                owed: None,
                under_way: 0,
                worked: item["worked"].as_bool().unwrap_or(false),
                idle: 0,
                missing: 0,
                key: text("key").and_then(|key| base64::engine::general_purpose::STANDARD.decode(key).ok()),
                name: text("name").unwrap_or_default(),
                progress: None,
                shown: None,
                shown_at: 0,
                ended: None,
                feed: None,
                far_failed: 0,
                phone: text("phone"),
            })
        })
        .collect()
}

/// Writes what is kept when it changed: the activities and what each was told.
fn keep(all: &[Activity]) {
    static LAST: Mutex<String> = Mutex::new(String::new());
    let items: Vec<Value> = all
        .iter()
        .filter(|activity| activity.ended.is_none())
        .map(|activity| {
            json!({
                "device": activity.device,
                "session": activity.session,
                "relay": activity.relay,
                "address": activity.address,
                "expires": activity.expires,
                "since": activity.since,
                "told": activity.told.word(),
                "worked": activity.worked,
                "key": activity.key.as_ref().map(|key| base64::engine::general_purpose::STANDARD.encode(key)),
                "name": activity.name,
                "phone": activity.phone,
            })
        })
        .collect();
    let text = Value::Array(items).to_string();
    let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    if *last == text {
        return;
    }
    let Some(file) = kept_file() else { return };
    let part = file.with_extension("json.part");
    let written = {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&part)
            .and_then(|mut out| out.write_all(text.as_bytes()))
    };
    if written.is_ok() && std::fs::rename(&part, &file).is_ok() {
        *last = text;
    }
}

/// A line in ~/Library/Logs/varp-push.log about how banners go: only with VARP_PUSH_TRACE=1
/// in the app's environment.
pub(super) fn trace(line: String) {
    use std::io::Write as _;
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VARP_PUSH_TRACE").is_ok_and(|value| value == "1")) {
        return;
    }
    let Some(home) = dirs::home_dir() else { return };
    let path = home.join("Library/Logs/varp-push.log");
    if std::fs::metadata(&path).is_ok_and(|meta| meta.len() > 2_000_000) {
        let _ = std::fs::rename(&path, path.with_extension("log.old"));
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis())
        .unwrap_or_default();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{stamp} {line}");
    }
}

fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// `push.activity`: `{"device", "session", "relay", "address", "expires",
/// "key", "name"}`, or with `"address": null` to forget the activities of that
/// phone for that session. Answers `{"here": …}`: whether the session runs on
/// this Mac. One that does not is not taken: the phone hands it to the Mac it
/// runs on.
pub(super) fn op(args: &Value, now: u64, here: bool, phone: Option<&str>) -> Result<Value, String> {
    let device = args["device"]
        .as_str()
        .filter(|device| devices::is_id(device))
        .ok_or("device: the phone's id")?;
    let text = |name: &str| args[name].as_str().filter(|value| !value.is_empty() && value.len() <= 200);
    let key = text("session").ok_or("session: the session's id")?.to_owned();
    let mut all = activities();
    // Handed again (a new address, the app back): what is already copied and read is kept.
    let before = all
        .iter()
        .position(|activity| activity.device == device && activity.session == key)
        .map(|index| all.remove(index));
    all.retain(|activity| !(activity.device == device && activity.session == key));
    if args["address"].is_null() {
        keep(&all);
        return Ok(json!({}));
    }
    if !here {
        return Ok(json!({ "here": false }));
    }
    let relay = text("relay")
        .filter(|relay| devices::is_relay(relay))
        .ok_or("relay: an https address")?;
    let address = args["address"]
        .as_str()
        .filter(|address| address.starts_with("v1.") && address.len() <= 1300)
        .ok_or("address: what the relay gave the phone for the activity")?;
    let expires = args["expires"].as_u64().ok_or("expires: when the address runs out")?;
    let sealing = args["key"]
        .as_str()
        .and_then(|key| base64::engine::general_purpose::STANDARD.decode(key).ok())
        .filter(|key| key.len() == 32);
    let name = args["name"].as_str().unwrap_or_default().chars().take(60).collect();
    all.retain(|activity| activity.expires > now);
    if all.len() >= MOST {
        let ended = all.iter().position(|activity| activity.ended.is_some());
        all.remove(ended.unwrap_or(0));
    }
    all.push(Activity {
        device: device.to_owned(),
        session: key,
        relay: relay.trim_end_matches('/').to_owned(),
        address: address.to_owned(),
        expires,
        since: now,
        told: Phase::Working,
        answered: false,
        owed: None,
        under_way: 0,
        worked: false,
        idle: 0,
        missing: 0,
        key: sealing,
        name,
        progress: None,
        shown: None,
        shown_at: 0,
        ended: None,
        feed: None,
        far_failed: 0,
        phone: phone.map(str::to_owned),
    });
    if let (Some(before), Some(new)) = (before.filter(|before| before.ended.is_none()), all.last_mut()) {
        new.progress = before.progress;
        new.feed = before.feed;
        new.far_failed = before.far_failed;
        trace(format!("kept the copy of {}", short(&new.session)));
    }
    keep(&all);
    trace(format!("take {} {} key={}", short(device), short(&all.last().map(|a| a.session.clone()).unwrap_or_default()), all.last().is_some_and(|a| a.key.is_some())));
    Ok(json!({ "here": true }))
}

/// Forgets every activity of these phones for notifications, and every activity the
/// removed paired phone `phone` started: it was removed.
pub(super) fn forget(devices: &[String], phone: &str) {
    let mut all = activities();
    let before = all.len();
    all.retain(|activity| {
        !devices.contains(&activity.device) && activity.phone.as_deref() != Some(phone)
    });
    if all.len() != before {
        keep(&all);
    }
}

/// Whether the activity that `device` has for `session` told it that the session is in `phase`:
/// then it needs no notification besides. `Some(false)`: it is still to be told, there. `None`:
/// it has no such activity, or none that anything reaches.
pub(super) fn covers(device: &str, session: &str, phase: Phase) -> Option<bool> {
    covered(&activities(), device, session, phase)
}

fn covered(all: &[Activity], device: &str, session: &str, phase: Phase) -> Option<bool> {
    let activity = all.iter().find(|activity| activity.device == device && activity.session == session)?;
    Some(activity.told == phase && !activity.answered)
}

pub(super) fn any() -> bool {
    !activities().is_empty()
}

/// Whether one of them still follows its session, which may be on another machine. One that has
/// ended is only known for a while.
pub(super) fn any_follows() -> bool {
    activities().iter().any(|activity| activity.ended.is_none())
}

/// The sessions this Mac knows of, by id, as the last look found them: a
/// phone asks whether the session it shows runs here.
static HERE: Mutex<Option<(u64, Vec<String>)>> = Mutex::new(None);

pub(super) fn saw(ids: Vec<String>, now: u64) {
    *HERE.lock().unwrap_or_else(PoisonError::into_inner) = Some((now, ids));
}

/// Whether `session` runs on this Mac, as far as a look in the last minute
/// knows. `None` when there was no such look.
pub(super) fn here(session: &str, now: u64) -> Option<bool> {
    let seen = HERE.lock().unwrap_or_else(PoisonError::into_inner);
    let (at, ids) = seen.as_ref()?;
    (now.saturating_sub(*at) < 60_000).then(|| ids.iter().any(|id| id == session))
}

/// What the sessions do now, and what is to be told for it. Reads the
/// conversations of the sessions that have an activity: run it where that may
/// take a moment.
pub(super) fn look(sessions: &[Seen], now: u64) -> Vec<Tell> {
    // A far conversation is copied from the start, so that the copy has caught up
    // by the time there is something to tell. Before the activities are taken: the far
    // machine is waited for, and a phone's own request needs them meanwhile.
    follow_far(sessions, now);
    let mut all = activities();
    for activity in all.iter() {
        if !sessions.iter().any(|seen| seen.id == activity.session) {
            trace(format!("unseen {} (missing {})", short(&activity.session), activity.missing));
        }
    }
    let doing: Vec<(String, Option<Doing>)> = sessions.iter().map(|seen| (seen.id.clone(), seen.doing)).collect();
    let mut tells = step(&mut all, &doing, now);
    // What an ended one says last is worked out before it goes.
    let host = super::ops::gethostname().unwrap_or_default();
    for tell in &mut tells {
        let Some(activity) = all.iter_mut().find(|activity| activity.address == tell.address) else {
            continue;
        };
        let seen = sessions.iter().find(|seen| seen.id == activity.session);
        if let Some((data, shown)) = seen.and_then(|seen| show(activity, seen, tell.phase, &host)) {
            tell.data = Some(data);
            tell.shown = Some(shown);
            activity.shown_at = now;
        }
        trace(format!(
            "tell {} {} end={} seen={} far={} feed={} data={} question={} choices={}",
            short(&activity.session),
            tell.phase.word(),
            tell.end,
            seen.is_some(),
            seen.is_some_and(|seen| seen.far.is_some()),
            activity.feed.is_some(),
            tell.data.as_ref().map_or(0, String::len),
            tell.shown.as_ref().is_some_and(|shown| shown.question.is_some()),
            tell.shown.as_ref().map_or(0, |shown| shown.choices.len()),
        ));
    }
    // What is shown changed while the phase stayed: told now and then.
    for activity in all.iter_mut() {
        let asked = activity.told == Phase::Asking
            && activity.shown.as_ref().is_none_or(|shown| shown.question.is_none() && shown.choices.is_empty());
        let every = if asked { QUESTION_SOON } else { SHOWN_EVERY };
        // Not while the phone does not know the phase yet, or something is on its way to it.
        let busy = activity.ended.is_some() || activity.owed.is_some() || now < activity.under_way;
        if busy || now.saturating_sub(activity.shown_at) < every {
            continue;
        }
        let Some(seen) = sessions.iter().find(|seen| seen.id == activity.session) else { continue };
        let Some((data, shown)) = show(activity, seen, activity.told, &host) else { continue };
        if activity.shown.as_ref() == Some(&shown) {
            continue;
        }
        trace(format!(
            "again {} {} data={} question={} choices={}",
            short(&activity.session),
            activity.told.word(),
            data.len(),
            shown.question.is_some(),
            shown.choices.len()
        ));
        activity.shown_at = now;
        activity.under_way = now + UNDER_WAY;
        tells.push(Tell {
            relay: activity.relay.clone(),
            address: activity.address.clone(),
            end: false,
            phase: activity.told,
            alert: false,
            at: now,
            data: Some(data),
            shown: Some(shown),
        });
    }
    keep(&all);
    tells
}

/// What is to be done about the copy of a far conversation, for one activity.
enum Far {
    /// It is opened: over this road, for the session of this name.
    Open(Route, String),
    /// The call that fills it has stopped and is started again.
    Resume(far::Feed),
}

/// Whether the copy of the activity's far conversation is to be opened now: there is none,
/// there is a key to seal what it shows with, and the last try is long enough ago.
fn opens_far(has_feed: bool, has_key: bool, far_failed: u64, now: u64) -> bool {
    !has_feed && has_key && (far_failed == 0 || now.saturating_sub(far_failed) >= FAR_AGAIN)
}

/// Another machine's session: its conversation is copied here over the road the
/// pane took, for as long as the activity lasts. Opened once; a failure is tried
/// again after [`FAR_AGAIN`]. A copy whose call has stopped is taken up again, and one
/// that is given up is let go, to be opened afresh later.
///
/// The far machine may take long to answer. The activities are held only to see what is to
/// be done and to put down what came of it, never while it is waited for: a phone that hands
/// over an activity meanwhile is answered at once.
fn follow_far(sessions: &[Seen], now: u64) {
    let mut wanted: Vec<(String, String, Far)> = Vec::new();
    {
        let mut all = activities();
        for activity in all.iter_mut().filter(|activity| activity.ended.is_none()) {
            let Some(seen) = sessions.iter().find(|seen| seen.id == activity.session) else { continue };
            let Some((route, name)) = &seen.far else { continue };
            let what = match activity.feed.as_mut().map(far::Feed::tend) {
                Some(far::Tend::Due) => activity.feed.take().map(Far::Resume),
                Some(far::Tend::Lost) => {
                    trace(format!("far copy of {} given up", short(&activity.session)));
                    activity.feed = None;
                    activity.far_failed = now.max(1);
                    None
                }
                Some(far::Tend::Runs | far::Tend::Waits) => None,
                None if opens_far(false, activity.key.is_some(), activity.far_failed, now) => Some(Far::Open(route.clone(), name.clone())),
                None => None,
            };
            if let Some(what) = what {
                wanted.push((activity.address.clone(), activity.session.clone(), what));
            }
        }
    }
    for (address, session, what) in wanted {
        // Waited for with nothing held.
        let (done, opened) = match what {
            Far::Open(route, name) => (far::open(&route, &name), true),
            Far::Resume(mut feed) => {
                feed.resume();
                (Ok((session.clone(), feed)), false)
            }
        };
        let mut all = activities();
        // An activity that ended meanwhile needs no copy: it goes as `done` does.
        let Some(activity) = all.iter_mut().find(|activity| activity.address == address && activity.session == session) else { continue };
        if activity.feed.is_some() || activity.ended.is_some() {
            continue;
        }
        match done {
            Ok((id, feed)) if id == activity.session => {
                // A copy that was taken up again is read on from where it was.
                if opened {
                    let mut progress = Progress::of(feed.path().to_owned());
                    progress.read();
                    activity.progress = Some(progress);
                    trace(format!("far open {} ok", short(&activity.session)));
                }
                activity.feed = Some(feed);
            }
            Ok((id, _)) => {
                trace(format!("far open {} other session {}", short(&activity.session), short(&id)));
                activity.far_failed = now.max(1);
            }
            Err(error) => {
                trace(format!("far open {} failed: {error:?}", short(&activity.session)));
                activity.far_failed = now.max(1);
            }
        }
    }
}

/// What the activity shows now, sealed, and as it is.
fn show(activity: &mut Activity, seen: &Seen, phase: Phase, host: &str) -> Option<(String, Shown)> {
    let key = activity.key.clone()?;
    let source = match (&seen.far, &seen.words) {
        // The copy is opened before the activities are looked at (`follow_far`).
        (Some(_), _) => Source::ClaudeFile(activity.feed.as_ref()?.path().to_owned()),
        (None, Source::Claude(session)) => {
            if activity.progress.is_none() {
                let file = super::super::transcript::session_file(&dirs::home_dir()?, session)?;
                activity.progress = Some(Progress::of(file));
            }
            seen.words.clone()
        }
        _ => return None,
    };
    let progress = activity.progress.as_mut()?;
    progress.read();
    let words = match phase {
        Phase::Asking => progress.question().or_else(|| source.question()),
        Phase::Done => source.answer(),
        _ => None,
    };
    let name = if activity.name.is_empty() { host } else { activity.name.as_str() };
    let shown = progress.shown(phase.word(), words, name);
    let data = seal::seal(&key, serde_json::to_string(&shown).ok()?.as_bytes())?;
    Some((data, shown))
}

/// What each activity is to be told now. The same again at every later look for as long as it is
/// so and the relay has not taken it ([`came`]), with a pause after each try.
fn step(all: &mut Vec<Activity>, sessions: &[(String, Option<Doing>)], now: u64) -> Vec<Tell> {
    let mut tells = Vec::new();
    all.retain_mut(|activity| {
        if activity.expires <= now {
            return false;
        }
        let doing = sessions.iter().find(|(key, _)| *key == activity.session).map(|(_, doing)| *doing);
        if let Some(at) = activity.ended {
            // What the agent does from now on the phone hears by notifications.
            let begun = matches!(doing, Some(Some(Doing::Working | Doing::Asking)));
            return !begun && now.saturating_sub(at) < ENDED_KEPT;
        }
        activity.missing = if doing.is_none() { activity.missing.saturating_add(1) } else { 0 };
        // What the phone does not know yet: whether it is the end, the phase, whether to alert.
        // What it does is not known just now: then everything stays as it is.
        let due = match doing {
            None if activity.missing < MISSING_LOOKS => return true,
            // The session went away: the tab was closed, the agent ended.
            None if now.saturating_sub(activity.since) > NEVER_STARTED || activity.worked => {
                Some((true, Phase::Stopped, false))
            }
            None | Some(None) => return true,
            Some(Some(Doing::Working)) => {
                activity.worked = true;
                activity.answered = true;
                activity.idle = 0;
                (activity.told != Phase::Working).then_some((false, Phase::Working, false))
            }
            Some(Some(Doing::Asking)) => {
                activity.worked = true;
                activity.idle = 0;
                let known = activity.told == Phase::Asking && !activity.answered;
                (!known).then_some((false, Phase::Asking, true))
            }
            Some(Some(Doing::Idle)) => {
                activity.idle = activity.idle.saturating_add(1);
                let finished = activity.worked && activity.idle >= IDLE_LOOKS;
                let never = !activity.worked && now.saturating_sub(activity.since) > NEVER_STARTED;
                (finished || never).then_some((true, Phase::Done, finished))
            }
        };
        let Some((end, phase, alert)) = due else {
            activity.owed = None;
            return true;
        };
        let owed = match activity.owed {
            Some(owed) if owed.phase == phase => owed,
            _ => Owed { phase, since: now, next: now },
        };
        activity.owed = Some(owed);
        if now < activity.under_way || now < owed.next {
            return true;
        }
        if now.saturating_sub(owed.since) >= OWED_MOST {
            // Given up. An activity that has ended goes with that.
            return !end;
        }
        activity.under_way = now + UNDER_WAY;
        tells.push(Tell {
            relay: activity.relay.clone(),
            address: activity.address.clone(),
            end,
            phase,
            alert,
            at: owed.since,
            data: None,
            shown: None,
        });
        true
    });
    tells
}

/// Puts down what became of `tell`. `why` says why the relay did not take it, `None` that it did.
fn came(all: &mut Vec<Activity>, tell: &Tell, why: Option<Why>, now: u64) {
    all.retain_mut(|activity| {
        if activity.address != tell.address {
            return true;
        }
        activity.under_way = 0;
        // Something else may be owed by now, also another question or another end than this one:
        // the relay may take longer than the agent takes to go on.
        let owed = activity.owed.as_mut().filter(|owed| owed.phase == tell.phase && owed.since == tell.at);
        match why {
            Some(Why::Passes) => {
                match owed {
                    Some(owed) => owed.next = now + pause(now.saturating_sub(owed.since)),
                    // Only what is shown did not get out: that is not tried at every look for as
                    // long as the relay is away.
                    None => activity.shown_at = now + SHOWN_EVERY,
                }
                return true;
            }
            // Nothing reaches it any more: the phone gets notifications again.
            Some(Why::Gone) => return false,
            Some(Why::Refused) if tell.end => return false,
            // It is not told a second time what the relay will not take a second time either.
            Some(Why::Refused) | None => {}
        }
        if owed.is_some() {
            activity.owed = None;
            activity.answered = false;
        } else if tell.end {
            // The agent has begun something new since: the phone hears of that by notifications.
            return false;
        }
        activity.told = tell.phase;
        if tell.shown.is_some() {
            activity.shown.clone_from(&tell.shown);
        }
        if tell.end {
            activity.ended = Some(now);
            // The copy of a far conversation ends with it.
            (activity.feed, activity.progress) = (None, None);
        }
        true
    });
}

/// Hands one update to the relay, and puts down what became of it. No look waits for this.
pub(super) async fn send(tell: Tell) {
    let body = json!({
        "to": tell.address,
        "activity": {
            "event": if tell.end { "end" } else { "update" },
            "phase": tell.phase.word(),
            "at": tell.at / 1000,
            "alert": tell.alert,
            "data": tell.data,
        },
    });
    // The relay's own client: it follows no redirect.
    let sent = super::relay_client()
        .post(format!("{}/v1/send", tell.relay))
        .timeout(RELAY_ANSWERS)
        .json(&body)
        .send()
        .await;
    let why = match sent {
        Ok(response) if response.status().as_u16() == 200 => None,
        Ok(response) => {
            let status = response.status().as_u16();
            log::info!("a Live Activity was not told: the relay answered {status}");
            trace(format!("relay answered {status}"));
            Some(if status == 410 || status == 400 { Why::Gone } else { Why::of(status) })
        }
        Err(_) => {
            log::info!("a Live Activity was not told: the relay could not be reached");
            trace("relay not reached".to_owned());
            Some(Why::Passes)
        }
    };
    // Not on this thread, which serves all phones: a look may hold the activities for seconds.
    let put_down = tokio::task::spawn_blocking(move || {
        let mut all = activities();
        came(&mut all, &tell, why, super::now());
        keep(&all);
    });
    let _ = put_down.await;
}

#[cfg(test)]
mod tests {
    use super::super::watch::Watch;
    use super::*;

    const HOUR: u64 = 3_600_000;

    fn started(session: &str, at: u64) -> Activity {
        Activity {
            device: "phone".to_owned(),
            session: session.to_owned(),
            relay: "https://push.example".to_owned(),
            address: format!("v1.{session}"),
            expires: at + 12 * HOUR,
            since: at,
            told: Phase::Working,
            answered: false,
            owed: None,
            under_way: 0,
            worked: false,
            idle: 0,
            missing: 0,
            key: None,
            name: String::new(),
            progress: None,
            shown: None,
            shown_at: 0,
            ended: None,
            feed: None,
            far_failed: 0,
            phone: None,
        }
    }

    /// A look after which the relay takes everything at once.
    fn step(all: &mut Vec<Activity>, sessions: &[(String, Option<Doing>)], now: u64) -> Vec<Tell> {
        let tells = super::step(all, sessions, now);
        for tell in &tells {
            came(all, tell, None, now);
        }
        all.retain(|activity| activity.ended.is_none());
        tells
    }

    fn told(tells: &[Tell]) -> Vec<(bool, Phase, bool)> {
        tells.iter().map(|tell| (tell.end, tell.phase, tell.alert)).collect()
    }

    #[test]
    fn an_activity_follows_its_session_to_the_end() {
        let mut all = vec![started("s", 0)];
        let at = |doing: Doing| vec![("s".to_owned(), Some(doing))];
        // Still idle before the message got there: nothing yet.
        assert!(step(&mut all, &at(Doing::Idle), 5_000).is_empty());
        assert!(step(&mut all, &at(Doing::Working), 10_000).is_empty());
        assert_eq!(told(&step(&mut all, &at(Doing::Asking), 15_000)), vec![(false, Phase::Asking, true)]);
        assert!(step(&mut all, &at(Doing::Asking), 20_000).is_empty());
        assert_eq!(told(&step(&mut all, &at(Doing::Working), 25_000)), vec![(false, Phase::Working, false)]);
        // Idle once between two steps is not the end.
        assert!(step(&mut all, &at(Doing::Idle), 30_000).is_empty());
        assert!(step(&mut all, &at(Doing::Working), 35_000).is_empty());
        assert!(step(&mut all, &at(Doing::Idle), 40_000).is_empty());
        assert_eq!(told(&step(&mut all, &at(Doing::Idle), 45_000)), vec![(true, Phase::Done, true)]);
        assert!(all.is_empty());
    }

    #[test]
    fn a_session_missing_from_a_look_or_two_goes_on() {
        let mut all = vec![started("s", 0)];
        let working = vec![("s".to_owned(), Some(Doing::Working))];
        step(&mut all, &working, 5_000);
        // The pane was drawn anew twice: the session was not found.
        assert!(step(&mut all, &[], 10_000).is_empty());
        assert!(step(&mut all, &[], 15_000).is_empty());
        assert!(step(&mut all, &working, 20_000).is_empty());
        assert_eq!(all.len(), 1);
        // Gone for three looks: it went away.
        assert!(step(&mut all, &[], 25_000).is_empty());
        assert!(step(&mut all, &[], 30_000).is_empty());
        assert_eq!(told(&step(&mut all, &[], 35_000)), vec![(true, Phase::Stopped, false)]);
    }

    #[test]
    fn an_activity_whose_session_never_starts_or_goes_away_ends() {
        let mut all = vec![started("s", 0), started("t", 0)];
        let idle = vec![("s".to_owned(), Some(Doing::Idle))];
        assert!(step(&mut all, &idle, 60_000).is_empty());
        assert!(step(&mut all, &idle, 100_000).is_empty());
        let tells = step(&mut all, &idle, 130_000);
        // s never worked: ended without an alert; t is nowhere: stopped.
        assert_eq!(told(&tells), vec![(true, Phase::Done, false), (true, Phase::Stopped, false)]);
        assert!(all.is_empty());
        let mut all = vec![started("s", 0)];
        all[0].expires = 1_000;
        assert!(step(&mut all, &idle, 2_000).is_empty());
        assert!(all.is_empty());
    }

    /// The phone knows only what the relay took: the rest is told again, after a pause, with the
    /// time from which on it was so.
    #[test]
    fn what_the_relay_did_not_take_is_told_again() {
        let mut all = vec![started("s", 0)];
        let look = |all: &mut Vec<Activity>, doing: Doing, now: u64| {
            super::step(all, &[("s".to_owned(), Some(doing))], now)
        };
        assert!(look(&mut all, Doing::Working, 5_000).is_empty());
        let asks = look(&mut all, Doing::Asking, 10_000);
        assert_eq!(told(&asks), vec![(false, Phase::Asking, true)]);
        // On its way: nothing more meanwhile, and the phone is not known to have it.
        assert!(look(&mut all, Doing::Asking, 15_000).is_empty());
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(false));
        came(&mut all, &asks[0], Some(Why::Passes), 16_000);
        assert!(look(&mut all, Doing::Asking, 20_000).is_empty());
        let asks = look(&mut all, Doing::Asking, 25_000);
        assert_eq!(told(&asks), vec![(false, Phase::Asking, true)]);
        assert_eq!(asks[0].at, 10_000);
        came(&mut all, &asks[0], None, 26_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(true));
        assert!(look(&mut all, Doing::Asking, 30_000).is_empty());

        // It works again, which the phone never hears of, and asks something else: that is news.
        let works = look(&mut all, Doing::Working, 35_000);
        assert_eq!(told(&works), vec![(false, Phase::Working, false)]);
        came(&mut all, &works[0], Some(Why::Passes), 36_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(false));
        let asks = look(&mut all, Doing::Asking, 40_000);
        assert_eq!(told(&asks), vec![(false, Phase::Asking, true)]);
        came(&mut all, &asks[0], None, 41_000);

        // Something else is on its way when the work ends: the end waits for it, and its time does
        // not change with that.
        let mut other = vec![started("s", 0)];
        look(&mut other, Doing::Working, 5_000);
        let asks = look(&mut other, Doing::Asking, 10_000);
        look(&mut other, Doing::Idle, 15_000);
        assert!(look(&mut other, Doing::Idle, 20_000).is_empty());
        came(&mut other, &asks[0], None, 24_000);
        let end = look(&mut other, Doing::Idle, 25_000);
        assert_eq!((told(&end), end[0].at), (vec![(true, Phase::Done, true)], 20_000));

        // The end: the activity stays until it was taken, and is given up after some hours.
        look(&mut all, Doing::Idle, 45_000);
        let end = look(&mut all, Doing::Idle, 50_000);
        assert_eq!(told(&end), vec![(true, Phase::Done, true)]);
        came(&mut all, &end[0], Some(Why::Passes), 51_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Done), Some(false));
        let end = look(&mut all, Doing::Idle, 50_000 + 5 * HOUR);
        assert_eq!((told(&end), end[0].at), (vec![(true, Phase::Done, true)], 50_000));
        came(&mut all, &end[0], Some(Why::Passes), 51_000 + 5 * HOUR);
        assert_eq!(all.len(), 1);
        assert!(look(&mut all, Doing::Idle, 50_000 + 6 * HOUR).is_empty());
        assert!(all.is_empty());
    }

    /// The relay may take longer than the agent takes to go on. A question that comes before the
    /// one before it is known to have arrived is told as well, and what follows an end is not
    /// taken for that end.
    #[test]
    fn what_comes_while_the_relay_is_slow_is_news_too() {
        let mut all = vec![started("s", 0)];
        let look = |all: &mut Vec<Activity>, doing: Doing, now: u64| {
            super::step(all, &[("s".to_owned(), Some(doing))], now)
        };
        look(&mut all, Doing::Working, 5_000);
        let first = look(&mut all, Doing::Asking, 10_000);
        assert!(look(&mut all, Doing::Working, 15_000).is_empty());
        assert!(look(&mut all, Doing::Asking, 20_000).is_empty());
        came(&mut all, &first[0], None, 21_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(false));
        let second = look(&mut all, Doing::Asking, 25_000);
        assert_eq!((told(&second), second[0].at), (vec![(false, Phase::Asking, true)], 20_000));
        came(&mut all, &second[0], None, 26_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(true));

        // Only what is shown did not get out: it is not tried again at the very next look.
        let shown = Tell { alert: false, at: 27_000, ..second[0].clone() };
        came(&mut all, &shown, Some(Why::Passes), 28_000);
        assert_eq!(all[0].shown_at, 28_000 + SHOWN_EVERY);
        assert_eq!(covered(&all, "phone", "s", Phase::Asking), Some(true));

        look(&mut all, Doing::Idle, 30_000);
        let end = look(&mut all, Doing::Idle, 35_000);
        assert_eq!(told(&end), vec![(true, Phase::Done, true)]);
        assert!(look(&mut all, Doing::Working, 40_000).is_empty());
        came(&mut all, &end[0], None, 41_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Done), None);
    }

    /// Nothing reaches a banner whose address is no good any more: its phone gets notifications
    /// again. One update that the relay will not take is not tried a second time.
    #[test]
    fn what_the_relay_refuses_is_not_told_again() {
        let asking = [("s".to_owned(), Some(Doing::Asking))];
        let mut all = vec![started("s", 0)];
        let asks = super::step(&mut all, &asking, 5_000);
        came(&mut all, &asks[0], Some(Why::Refused), 6_000);
        assert!(super::step(&mut all, &asking, 90_000).is_empty());
        assert_eq!(all.len(), 1);
        for why in [Why::Gone, Why::Refused] {
            let mut all = vec![started("s", 0), started("t", 0)];
            let gone = super::step(&mut all, &[], 200_000);
            assert!(gone.is_empty(), "missing from one look only");
            super::step(&mut all, &[], 205_000);
            let ends = super::step(&mut all, &[], 210_000);
            assert_eq!(ends.len(), 2);
            came(&mut all, &ends[0], Some(why), 211_000);
            assert_eq!(covered(&all, "phone", "s", Phase::Stopped), None);
            assert_eq!(covered(&all, "phone", "t", Phase::Stopped), Some(false));
        }
    }

    /// A session that has finished is told to a phone once, in the order `run` goes: by the
    /// activity the phone has for it, or by a notification when nothing reaches that activity.
    #[test]
    fn a_session_that_finished_is_told_once_to_a_phone_with_an_activity() {
        for (why, ends, notifications) in [(None, 1, 0), (Some(Why::Gone), 0, 1)] {
            let mut all = vec![started("s", 0)];
            let mut watch = Watch::default();
            let mut heard = (0, 0);
            for look in 1..=20 {
                let now = look * 5_000;
                let doing = if look <= 3 { Doing::Working } else { Doing::Idle };
                let due = watch.step(now, &[("s".to_owned(), Some(doing), 0)], || true);
                let tells = super::step(&mut all, &[("s".to_owned(), Some(doing))], now);
                // The notification is not needed, or not yet: as in `about`.
                for due in due {
                    match covered(&all, "phone", "s", Phase::Done) {
                        Some(true) => {}
                        Some(false) => watch.again(&due, now),
                        None => heard.1 += 1,
                    }
                }
                for tell in tells {
                    came(&mut all, &tell, why, now + 1_000);
                    heard.0 += usize::from(why.is_none() && tell.alert);
                }
            }
            assert_eq!(heard, (ends, notifications), "{why:?}");
        }
        // What the agent does after that is news again.
        let mut all = vec![started("s", 0)];
        let look = |doing| [("s".to_owned(), Some(doing))];
        super::step(&mut all, &look(Doing::Working), 5_000);
        super::step(&mut all, &look(Doing::Idle), 10_000);
        let end = super::step(&mut all, &look(Doing::Idle), 15_000);
        came(&mut all, &end[0], None, 16_000);
        super::step(&mut all, &look(Doing::Idle), 20_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Done), Some(true));
        super::step(&mut all, &look(Doing::Working), 25_000);
        assert_eq!(covered(&all, "phone", "s", Phase::Done), None);
    }

    /// The same with the relay itself, which is not reached.
    #[tokio::test]
    async fn an_activity_hears_later_when_the_relay_is_not_reached() {
        // In a test the app's settings come with a stand-in web server that cannot be made on
        // one of the runtime's own threads: made here, before the first request.
        let settings = tokio::task::spawn_blocking(|| {
            let _ = warp_core::channel::ChannelState::server_root_url();
        });
        settings.await.expect("the settings");
        let now = super::super::now();
        let args = json!({ "device": "phone-n", "session": "s-n", "relay": "http://127.0.0.1:9",
            "address": "v1.nobody", "expires": now + 12 * HOUR });
        op(&args, now, true, None).expect("taken");
        // Taken out of what all tests share before anything else looks at it.
        let own = || -> Vec<Activity> {
            let mut all = activities();
            let (own, others) = std::mem::take(&mut *all).into_iter().partition(|activity: &Activity| activity.session == "s-n");
            *all = others;
            own
        };
        let mut all = own();
        let asking = [("s-n".to_owned(), Some(Doing::Asking))];
        let asks = super::step(&mut all, &asking, now);
        assert_eq!(told(&asks), vec![(false, Phase::Asking, true)]);
        activities().append(&mut all);
        send(asks[0].clone()).await;
        let mut all = own();
        assert_eq!(covered(&all, "phone-n", "s-n", Phase::Asking), Some(false));
        let again = super::step(&mut all, &asking, now + 60_000);
        assert_eq!(told(&again), vec![(false, Phase::Asking, true)]);
    }

    #[test]
    fn a_phone_hands_over_an_activity_and_takes_it_back() {
        let args = json!({ "device": "phone-x", "session": "s-9",
            "relay": "https://push.example/", "address": "v1.abc", "expires": 9_000_000u64 });
        let covers = |device: &str, session: &str| covers(device, session, Phase::Asking).is_some();
        assert_eq!(op(&args, 1_000, false, None).expect("answered"), json!({ "here": false }));
        assert!(!covers("phone-x", "s-9"));
        op(&args, 1_000, true, None).expect("taken");
        assert!(covers("phone-x", "s-9"));
        assert!(!covers("phone-y", "s-9"));
        assert!(op(&json!({ "device": "phone-x", "session": "s-9", "relay": "file:///x",
            "address": "v1.abc", "expires": 1 }), 1_000, true, None).is_err());
        op(&json!({ "device": "phone-x", "session": "s-9", "address": null }), 1_000, true, None).expect("forgotten");
        assert!(!covers("phone-x", "s-9"));
        // Handed over by a paired phone, ended when that phone is removed, also when it
        // has no registration for notifications.
        op(&args, 1_000, true, Some("ssh-ed25519 AAAAPHONE")).expect("taken");
        assert!(covers("phone-x", "s-9"));
        forget(&[], "ssh-ed25519 AAAAPHONE");
        assert!(!covers("phone-x", "s-9"));
    }

    /// The activities are held while a look reads a whole conversation, which can take seconds.
    /// A phone that says something about an activity meanwhile waits for that alone: the one
    /// thread that serves all phones goes on.
    #[tokio::test]
    async fn a_phone_that_waits_for_the_activities_holds_up_nobody_else() {
        // The session runs here, as a look has found: nothing is looked at for the answer.
        saw(vec!["s-7".to_owned()], super::super::now());
        let (holds, held) = tokio::sync::oneshot::channel::<()>();
        let (let_go, read) = std::sync::mpsc::channel::<()>();
        let look = std::thread::spawn(move || {
            let _all = activities();
            let _ = holds.send(());
            let _ = read.recv_timeout(Duration::from_secs(10));
        });
        held.await.expect("a look holds the activities");
        let asked = tokio::spawn(async {
            let args = json!({ "device": "phone-z", "session": "s-7", "address": null });
            super::super::op("push.activity", &args, None).await
        });
        // This test has one thread, as the bridge has.
        let begun = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(begun.elapsed() < Duration::from_secs(5), "it was held up");
        assert!(!asked.is_finished());
        let _ = let_go.send(());
        let answer = asked.await.expect("it is answered").expect("it is taken");
        assert_eq!(answer, json!({}));
        look.join().expect("the look ended");
    }

    #[test]
    fn a_far_copy_is_opened_once_and_tried_again_later() {
        // No copy yet, and a key to seal what it shows with.
        assert!(opens_far(false, true, 0, 5_000));
        // Without a key only the phase is told: nothing is read.
        assert!(!opens_far(false, false, 0, 5_000));
        assert!(!opens_far(true, true, 0, 5_000));
        // The last try failed: not again before a while has passed.
        assert!(!opens_far(false, true, 5_000, 5_000 + FAR_AGAIN - 1));
        assert!(opens_far(false, true, 5_000, 5_000 + FAR_AGAIN));
    }
}
