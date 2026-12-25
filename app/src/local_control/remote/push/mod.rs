//! Notifications for a phone: an agent on this Mac asks something, or has
//! finished.
//!
//! A phone that is not connected can only be reached through its maker's push
//! service, and that takes messages only from whoever holds the phone app's
//! key. This app does not hold it, and must not: anyone can download it. So
//! what is to be told is sealed for the one phone (`seal`) and handed to a
//! relay, which holds the key and passes on what it cannot read. All of it is
//! described in `protocol/PUSH.md` in the phone app's repository.
//!
//! Nothing here runs until a phone has registered itself over the bridge
//! (`push.register`); the phone's owner turned notifications on there. From
//! then on the sessions of this Mac are looked at every few seconds:
//!
//! - those in a tab of the app, and those in a session of tmux, screen and the like (they
//!   go on when no tab shows them). A session a tab shows from another
//!   machine is that machine's to tell about;
//! - `watch` says when something is due; `there` says whether the person is
//!   at the Mac, or at another computer in a terminal on this Mac, and then
//!   nothing is sent;
//! - a phone on which the session is open right now (`push.seen`) is not told
//!   about that session.
//!
//! What the relay did not take because it was not reached is told later, for as
//! long as it is so ([`Why::Passes`], `watch`): a Mac on a poor line may have no
//! internet just when an agent asks.

mod activity;
mod devices;
mod progress;
mod seal;
mod there;
mod watch;
mod words;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use self::activity::Phase;
use self::devices::{Device, Last};
use self::watch::{Doing, Due, Watch};
use self::words::Source;
use super::agent::now;
use super::keeper::Look;
use super::{BridgeSpawner, OpError, OpResult, ops, shown};

/// How often the sessions are looked at while a phone wants to be told.
const LOOK_EVERY: Duration = Duration::from_secs(5);

/// How long a phone's word that a session is open on it is believed.
const SEEN_FOR: Duration = Duration::from_secs(45);

/// How long the relay has to answer.
const RELAY_ANSWERS: Duration = Duration::from_secs(20);

/// For how long the relay keeps a message for a phone that cannot be
/// reached, in seconds. A question is worth telling for as long as the relay
/// may keep it; that an agent finished, for some hours.
const ASK_KEPT: u64 = 86_400;
const DONE_KEPT: u64 = 21_600;
const TEST_KEPT: u64 = 300;

/// A session that is watched.
#[derive(Debug, Clone)]
struct Session {
    /// Tells it from every other: the agent's id and the session's.
    key: String,
    agent: (String, String),
    id: String,
    name: String,
    doing: Option<Doing>,
    since: u64,
    /// The tab and the pane that show it, when one does.
    shown: Option<(String, String)>,
    words: Source,
}

/// The pane each phone says its owner is looking at, and since when it said so.
static SEEN: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

fn looks_at(device: &str, pane: &str) -> bool {
    SEEN.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .and_then(|seen| seen.get(device))
        .is_some_and(|(seen, at)| seen == pane && at.elapsed() < SEEN_FOR)
}

fn device_of(args: &Value) -> Result<String, OpError> {
    args["device"]
        .as_str()
        .filter(|device| devices::is_id(device))
        .map(str::to_owned)
        .ok_or_else(|| OpError::bad_request("device: the phone's id"))
}

/// The `push.` operations.
pub(super) async fn op(op: &str, args: &Value, phone: Option<&str>) -> OpResult {
    match op {
        "push.register" => {
            let mut device = Device::from_args(args).map_err(OpError::bad_request)?;
            device.phone = phone.map(str::to_owned);
            let put = tokio::task::spawn_blocking(move || devices::put(device)).await;
            if !put.unwrap_or(false) {
                return Err(OpError::new(
                    "push_failed",
                    "too many phones are registered with this computer",
                ));
            }
            Ok(json!({ "host": ops::gethostname() }))
        }
        "push.unregister" => {
            let device = device_of(args)?;
            let removed = tokio::task::spawn_blocking(move || devices::remove(&device)).await;
            Ok(json!({ "removed": removed.unwrap_or(false) }))
        }
        "push.get" => {
            let device = device_of(args)?;
            let found = tokio::task::spawn_blocking(move || devices::get(&device)).await;
            Ok(match found.ok().flatten() {
                Some(device) => device.shown(),
                None => json!({ "registered": false }),
            })
        }
        "push.test" => {
            let id = device_of(args)?;
            let found = tokio::task::spawn_blocking(move || devices::get(&id)).await;
            let device = found.ok().flatten().ok_or_else(|| {
                OpError::not_found("that phone is not registered: push.register comes first")
            })?;
            let message = json!({
                "v": 1,
                "id": uuid::Uuid::new_v4().to_string(),
                "kind": "test",
                "at": now(),
                "machine": device.machine,
                "host": ops::gethostname(),
            });
            tell(&device, "test", &message, None, TEST_KEPT)
                .await
                .map(|()| json!({}))
                .map_err(|(_, error)| OpError::new("push_failed", error))
        }
        "push.activity" => {
            let session = args["session"].as_str().unwrap_or_default().to_owned();
            // A session a tab here shows is followed from here, also one that
            // runs on the machine the tab is connected to.
            let here = match activity::here(&session, now()) {
                Some(true) => true,
                _ => shows(session).await,
            };
            // Not on this thread, which serves all phones: the activities are held while a look
            // reads a whole conversation for the first time, and a long one takes it seconds.
            let (args, phone) = (args.clone(), phone.map(str::to_owned));
            let take = move || activity::op(&args, now(), here, phone.as_deref());
            tokio::task::spawn_blocking(take)
                .await
                .map_err(|_| OpError::new("unavailable", "the activity was not taken"))?
                .map_err(OpError::bad_request)
        }
        "push.seen" => {
            let device = device_of(args)?;
            let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
            let seen = seen.get_or_insert_with(HashMap::new);
            match args["pane"].as_str().filter(|pane| !pane.is_empty()) {
                Some(pane) => seen.insert(device, (pane.to_owned(), Instant::now())),
                None => seen.remove(&device),
            };
            Ok(json!({}))
        }
        other => Err(OpError::new(
            "unknown_op",
            format!("unknown operation {other:?}"),
        )),
    }
}

/// A paired phone was removed: what it registered for notifications and Live Activities
/// goes with it, so the relay is told nothing more for it.
pub(super) fn forget_phone(phone: &str, none_left: bool) {
    let gone = devices::forget_phone(phone, none_left);
    if !gone.is_empty() {
        log::info!("removed phone: {} registration(s) for notifications forgotten", gone.len());
    }
    activity::forget(&gone, phone);
}

/// Tells every phone that gets notifications from this Mac that another
/// phone was just paired with it, so that a phone nobody meant to add does
/// not go unnoticed.
pub(super) fn paired(phone: &str) {
    let host = ops::gethostname().unwrap_or_else(|| "this computer".to_owned());
    let text = format!(
        "\u{201c}{phone}\u{201d} can now control {host}. Not you? In Varp on {host}, open Settings \u{203a} Remote Control and remove it."
    );
    tokio::spawn(async move {
        let all = tokio::task::spawn_blocking(devices::all).await.unwrap_or_default();
        for device in all {
            let message = json!({
                "v": 1,
                "id": uuid::Uuid::new_v4().to_string(),
                "kind": "paired",
                "at": now(),
                "machine": device.machine,
                "host": host,
                "text": text,
            });
            if let Err((_, error)) = tell(&device, "paired", &message, None, DONE_KEPT).await {
                log::info!("a phone was not told of the new one: {error}");
            }
        }
    });
}

/// Starts the watch. It ends with the runtime, and does nothing while no
/// phone is registered.
pub(super) fn start(runtime: &Handle, spawner: BridgeSpawner) {
    let _ = SPAWNER.set(spawner.clone());
    runtime.spawn(run(spawner));
}

/// The way to the app's panes, for an operation that needs to see them.
static SPAWNER: std::sync::OnceLock<BridgeSpawner> = std::sync::OnceLock::new();

/// Whether a pane of this Mac shows `session`, running here or on the machine
/// the pane is connected to, or tmux runs it here.
async fn shows(session: String) -> bool {
    let panes = match SPAWNER.get() {
        Some(spawner) => spawner.spawn(|_, ctx| shown::panes(ctx)).await.unwrap_or_default(),
        None => shown::Panes::default(),
    };
    tokio::task::spawn_blocking(move || {
        look(panes, true).is_some_and(|(sessions, _, far)| {
            sessions.iter().any(|seen| seen.id == session) || far.iter().any(|seen| seen.id == session)
        })
    })
    .await
    .unwrap_or(false)
}

/// A notification on its way to the relay.
struct Telling {
    /// The phone it is for.
    phone: String,
    due: Due,
    /// Whether it is due again.
    task: JoinHandle<bool>,
}

async fn run(spawner: BridgeSpawner) {
    // What each phone was told, by its id.
    let mut watches: HashMap<String, Watch> = HashMap::new();
    // No look waits for the relay: one that is not reached says so after a while only.
    let mut telling: Vec<Telling> = Vec::new();
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        let (ended, going): (Vec<_>, Vec<_>) =
            telling.into_iter().partition(|one| one.task.is_finished());
        telling = going;
        for one in ended {
            if let (Ok(true), Some(watch)) = (one.task.await, watches.get_mut(&one.phone)) {
                watch.again(&one.due, now());
            }
        }
        let phones = tokio::task::spawn_blocking(devices::all)
            .await
            .unwrap_or_default();
        // A phone that registers later starts with what is so then.
        watches.retain(|id, _| phones.iter().any(|phone| phone.device == *id));
        if phones.is_empty() && !activity::any() {
            continue;
        }
        let Ok(panes) = spawner.spawn(|_, ctx| shown::panes(ctx)).await else {
            return;
        };
        // The watches go along and come back: asking who is there asks tmux.
        let looked = tokio::task::spawn_blocking(move || {
            // Sessions of other machines matter only to an activity, and only until it has ended.
            let Some((sessions, seen_here, far)) = look(panes, activity::any_follows()) else {
                return (watches, None);
            };
            let seen: Vec<_> = sessions
                .iter()
                .map(|session| (session.key.clone(), session.doing, session.since))
                .collect();
            // Asked once for all phones, and only when something is due.
            let mut known = None;
            let mut away = || *known.get_or_insert_with(|| there::away(&seen_here));
            let mut due = Vec::new();
            for phone in phones {
                let watch = watches.entry(phone.device.clone()).or_default();
                let news = watch.step(now(), &seen, &mut away);
                due.extend(news.into_iter().map(|due| (phone.clone(), due)));
            }
            let ids = sessions.iter().map(|session| session.id.clone()).chain(far.iter().map(|seen| seen.id.clone())).collect();
            activity::saw(ids, now());
            let tells = match activity::any() {
                true => {
                    let mut seen: Vec<_> = sessions
                        .iter()
                        .map(|session| activity::Seen {
                            id: session.id.clone(),
                            doing: session.doing,
                            words: session.words.clone(),
                            far: None,
                        })
                        .collect();
                    seen.extend(far.into_iter().filter(|far| !seen.iter().any(|near| near.id == far.id)).collect::<Vec<_>>());
                    activity::look(&seen, now())
                }
                false => Vec::new(),
            };
            (watches, Some((sessions, due, tells)))
        });
        let Ok((kept, found)) = looked.await else {
            watches = HashMap::new();
            continue;
        };
        watches = kept;
        // It could not be told what runs: nothing has changed for all that is known.
        let Some((sessions, due, tells)) = found else {
            continue;
        };
        for tell in tells {
            tokio::spawn(activity::send(tell));
        }
        for (phone, due) in due {
            let Some(session) = sessions.iter().find(|session| session.key == due.session()) else {
                continue;
            };
            // One at a time about a session: what is older must not arrive after what is newer.
            let waits = telling
                .iter()
                .any(|one| one.phone == phone.device && one.due.session() == due.session());
            if waits {
                if let Some(watch) = watches.get_mut(&phone.device) {
                    watch.again(&due, now());
                }
                continue;
            }
            telling.push(Telling {
                phone: phone.device.clone(),
                task: tokio::spawn(about(phone, session.clone(), due.clone())),
                due,
            });
        }
    }
}

/// The sessions of this Mac that are watched, and what runs here.
/// With `far`, also the sessions panes show from other machines: those are
/// for activities only, notifications about them come from their own machine.
fn look(panes: shown::Panes, far: bool) -> Option<(Vec<Session>, Look, Vec<activity::Seen>)> {
    let wanted = shown::Wanted { far, named: false };
    let found = shown::look(panes, wanted)?;
    let far_seen: Vec<activity::Seen> = found
        .places
        .iter()
        .filter(|place| place.far)
        .filter_map(|place| {
            Some(activity::Seen {
                id: place.session.clone(),
                doing: Doing::of(&place.status),
                words: Source::Unknown,
                far: Some((place.route.clone()?, place.name.clone())),
            })
        })
        .collect();
    let mut sessions: Vec<Session> = found
        .places
        .iter()
        .filter(|place| !place.far)
        .map(|place| Session {
            key: format!("{}:{}", place.agent.0, place.session),
            agent: place.agent.clone(),
            id: place.session.clone(),
            name: place.name.clone(),
            doing: Doing::of(&place.status),
            since: place.updated,
            shown: Some((place.tab().to_owned(), place.pane.clone())),
            words: match (&place.chat, place.agent.0.as_str()) {
                (Some(chat), _) => Source::Items(chat.clone()),
                (None, "claude") => Source::Claude(place.session.clone()),
                _ => Source::Unknown,
            },
        })
        .collect();
    // What a keeper of sessions runs and is in no tab. (Claude Code's own background sessions go on
    // without the supervisor that started them.)
    let mut known: HashSet<String> = sessions.iter().map(|session| session.key.clone()).collect();
    let look = &found.look;
    for record in &found.look.records {
        let key = format!("claude:{}", record.session);
        let runs = look.processes.contains_key(&record.pid)
            && record.is_live()
            && (!record.tmux.is_empty() || record.job.is_some() || look.is_kept(record.pid));
        if record.helper || !runs || !known.insert(key.clone()) {
            continue;
        }
        sessions.push(Session {
            key,
            agent: ("claude".to_owned(), "Claude Code".to_owned()),
            id: record.session.clone(),
            name: record.name.clone(),
            doing: Doing::of(&record.status),
            since: record.updated,
            shown: None,
            words: Source::Claude(record.session.clone()),
        });
    }
    for report in &found.reports {
        let listed = report.listed();
        let key = format!("{}:{}", listed.agent.id, listed.id);
        if !look.is_kept(report.pid()) || !known.insert(key.clone()) {
            continue;
        }
        sessions.push(Session {
            key,
            agent: (listed.agent.id.into_owned(), listed.agent.name.into_owned()),
            id: listed.id,
            name: listed.name,
            doing: Doing::of(listed.status),
            since: listed.updated,
            shown: None,
            words: report.chat().map_or(Source::Unknown, Source::Items),
        });
    }
    Some((sessions, found.look, far_seen))
}

/// Whether `device` wants to hear this about `session`.
fn wants(device: &Device, session: &Session, kind: &str, worked: Option<u64>) -> bool {
    let wanted = match kind {
        "ask" => device.want.ask,
        _ => device.want.done && worked.is_some_and(|worked| worked >= device.want.done_after),
    };
    let name = match session.name.is_empty() {
        true => &session.id,
        false => &session.name,
    };
    wanted && !device.muted.contains(name)
}

/// Tells a phone what is `due`, if it wants to hear it. Whether it is due again: the relay did not
/// take it for now, or a Live Activity of that phone has yet to tell it.
async fn about(device: Device, session: Session, due: Due) -> bool {
    let (kind, worked, phase) = match due {
        Due::Ask { .. } => ("ask", None, Phase::Asking),
        Due::Done { worked, .. } => ("done", Some(worked), Phase::Done),
    };
    if !wants(&device, &session, kind, worked) {
        return false;
    }
    let shown = session.shown.as_ref();
    if shown.is_some_and(|(_, pane)| looks_at(&device.device, pane)) {
        return false;
    }
    // Not on this thread, which serves all phones: a look may hold the activities for seconds.
    let (phone, id) = (device.device.clone(), session.id.clone());
    let covers = tokio::task::spawn_blocking(move || activity::covers(&phone, &id, phase));
    if let Some(told) = covers.await.ok().flatten() {
        return !told;
    }
    let source = session.words.clone();
    let text = tokio::task::spawn_blocking(move || match kind {
        "ask" => source.question(),
        _ => source.answer(),
    })
    .await
    .ok()
    .flatten();
    let mut message = json!({
        "v": 1,
        "id": uuid::Uuid::new_v4().to_string(),
        "kind": kind,
        "at": now(),
        "machine": device.machine,
        "host": ops::gethostname(),
        "agent": { "id": session.agent.0, "name": session.agent.1 },
        "session": { "id": session.id, "name": session.name },
    });
    if let Some((tab, pane)) = &session.shown {
        message["tab"] = json!(tab);
        message["pane"] = json!(pane);
    }
    if let Some(text) = &text {
        message["text"] = json!(text);
    }
    if let Some(worked) = worked {
        message["worked"] = json!(worked);
    }
    let kept = if kind == "ask" { ASK_KEPT } else { DONE_KEPT };
    let collapse = collapse(&device, &session.key);
    let Err((why, error)) = tell(&device, kind, &message, Some(collapse), kept).await else {
        return false;
    };
    // Said once for as long as it stays the same: it may be tried for hours.
    let before = device.last.as_ref().and_then(|last| last.error.as_deref());
    if before != Some(error.as_str()) {
        log::info!("a notification did not go out: {error}");
    }
    why == Why::Passes
}

/// What makes a later notification about a session take the place of the one
/// before it on that phone. It says nothing to anyone who has not the
/// phone's key.
fn collapse(device: &Device, session: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(device.key.as_bytes());
    hash.update([0]);
    hash.update(session.as_bytes());
    hash.finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Why the relay did not take something, as far as it matters for what is done next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    /// The address is of no use any more: the phone has to register again.
    Gone,
    /// It passes: the relay was not reached, or has too much to do.
    Passes,
    /// The relay does not take this, now or later.
    Refused,
}

impl Why {
    /// By the status of an answer that says nothing about the address.
    fn of(status: u16) -> Self {
        match status {
            429 | 500..=599 => Self::Passes,
            _ => Self::Refused,
        }
    }
}

/// Seals `message` for the phone and hands it to the relay. The error says
/// what went wrong, in words a person can read.
async fn tell(
    device: &Device,
    kind: &str,
    message: &Value,
    collapse: Option<String>,
    kept: u64,
) -> Result<(), (Why, String)> {
    let result = hand_over(device, message, collapse, kept).await;
    let last = Last {
        at: now(),
        kind: kind.to_owned(),
        ok: result.is_ok(),
        error: result.as_ref().err().map(|(_, error)| error.clone()),
    };
    let id = device.device.clone();
    // An address the relay no longer passes on to is of no use: the phone
    // sees that it is not registered and registers again.
    let forget = matches!(&result, Err((Why::Gone, _)));
    let _ = tokio::task::spawn_blocking(move || match forget {
        true => drop(devices::remove(&id)),
        false => devices::told(&id, last),
    })
    .await;
    result
}

/// The most of a relay's answer that is read: it says a word, and a reason at most.
const RELAY_SAYS_MOST: usize = 16 * 1024;

/// The client for the relay. It follows no redirect: what is handed over carries a phone's
/// address, and goes to the relay that phone named and nowhere a relay points to.
fn relay_client() -> &'static http_client::Client {
    static CLIENT: OnceLock<http_client::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // A connection that died with the network under it is given up. Without this every
            // later try goes into the same one, also when the network is back.
            .http2_keep_alive_interval(Duration::from_secs(10))
            .http2_keep_alive_timeout(Duration::from_secs(15));
        http_client::Client::from_client_builder(builder).unwrap_or_else(|_| http_client::Client::new_external())
    })
}

/// What the relay said, when it is not more than [`RELAY_SAYS_MOST`]: a relay that goes on and
/// on is not listened to, and its answer says nothing.
async fn said_by(response: http_client::Response) -> Value {
    use futures::StreamExt as _;

    let mut parts = std::pin::pin!(response.bytes_stream());
    let mut said: Vec<u8> = Vec::new();
    while let Some(Ok(part)) = parts.next().await {
        if !fits(said.len(), part.len()) {
            return Value::Null;
        }
        said.extend_from_slice(&part);
    }
    serde_json::from_slice(&said).unwrap_or_default()
}

/// Whether `more` bytes still fit into an answer of which `read` bytes were read.
fn fits(read: usize, more: usize) -> bool {
    read.checked_add(more).is_some_and(|all| all <= RELAY_SAYS_MOST)
}

/// What an answer of the relay that is not "taken" means: what is done about it, and what to
/// say about it.
fn refusal(status: u16, said: &Value) -> (Why, String) {
    let failed = |text: &str| (Why::of(status), text.to_owned());
    let word = said["error"].as_str().unwrap_or_default();
    match word {
        "gone" => (Why::Gone, "the phone no longer takes notifications".to_owned()),
        "expired" | "bad_address" => (Why::Gone, "the phone's address is no longer good".to_owned()),
        "rate" => failed("too many notifications at once"),
        "too_large" => failed("the message was too long"),
        "upstream" => {
            let reason = said["reason"].as_str().filter(|reason| !reason.is_empty());
            let reason = reason.map_or(String::new(), |reason| format!(" ({reason})"));
            failed(&format!("the push service did not take it{reason}"))
        }
        _ => failed(&format!("the relay answered {status}")),
    }
}

/// Hands `message` to the relay, sealed. The error is why it was not taken, and what the relay
/// said.
async fn hand_over(
    device: &Device,
    message: &Value,
    collapse: Option<String>,
    kept: u64,
) -> Result<(), (Why, String)> {
    let failed = |text: &str| (Why::Refused, text.to_owned());
    let key = device
        .key()
        .ok_or_else(|| failed("the phone's key is not one"))?;
    let data = seal::seal(&key, message.to_string().as_bytes())
        .ok_or_else(|| failed("the message could not be sealed"))?;
    let mut body = json!({ "to": device.address, "data": data, "ttl": kept });
    if let Some(collapse) = collapse {
        body["collapse"] = json!(collapse);
    }
    let request = relay_client()
        .post(format!("{}/v1/send", device.relay))
        .timeout(RELAY_ANSWERS)
        .json(&body)
        .send();
    let response = request
        .await
        .map_err(|_| (Why::Passes, "the relay could not be reached".to_owned()))?;
    let status = response.status().as_u16();
    if status == 200 {
        return Ok(());
    }
    let said = said_by(response).await;
    Err(refusal(status, &said))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(want: (bool, bool, u64), muted: &[&str]) -> Device {
        Device {
            device: "d".to_owned(),
            name: String::new(),
            machine: "M".to_owned(),
            relay: "https://push.example".to_owned(),
            address: "v1.a".to_owned(),
            expires: 0,
            key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_owned(),
            want: devices::Want {
                ask: want.0,
                done: want.1,
                done_after: want.2,
            },
            muted: muted.iter().map(|name| (*name).to_owned()).collect(),
            last: None,
            phone: None,
        }
    }

    fn session(name: &str) -> Session {
        Session {
            key: "claude:s-1".to_owned(),
            agent: ("claude".to_owned(), "Claude Code".to_owned()),
            id: "s-1".to_owned(),
            name: name.to_owned(),
            doing: None,
            since: 0,
            shown: None,
            words: Source::Unknown,
        }
    }

    #[test]
    fn a_phone_hears_what_it_wants() {
        let both = device((true, true, 60), &[]);
        assert!(wants(&both, &session("API"), "ask", None));
        assert!(wants(&both, &session("API"), "done", Some(60)));
        assert!(!wants(&both, &session("API"), "done", Some(59)));
        assert!(!wants(
            &device((false, true, 0), &[]),
            &session("API"),
            "ask",
            None
        ));
        assert!(!wants(
            &device((true, false, 0), &[]),
            &session("API"),
            "done",
            Some(900)
        ));
        // A muted session, by its name, and by its id when it has none.
        assert!(!wants(
            &device((true, true, 0), &["API"]),
            &session("API"),
            "ask",
            None
        ));
        assert!(wants(
            &device((true, true, 0), &["API"]),
            &session("DOCS"),
            "ask",
            None
        ));
        assert!(!wants(
            &device((true, true, 0), &["s-1"]),
            &session(""),
            "ask",
            None
        ));
    }

    /// Against a relay on this Mac (`node relay/test/local.mjs` in the phone app's
    /// repository), with an address that relay gave out:
    /// `VARP_PUSH_RELAY=http://127.0.0.1:18941 VARP_PUSH_ADDRESS=v1.… cargo test -p warp --lib
    /// reaches_the_relay -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn a_message_reaches_the_relay() {
        let mut phone = device((true, true, 0), &[]);
        phone.relay = std::env::var("VARP_PUSH_RELAY").expect("VARP_PUSH_RELAY");
        phone.address = std::env::var("VARP_PUSH_ADDRESS").expect("VARP_PUSH_ADDRESS");
        let message = json!({
            "v": 1, "id": "live", "kind": "ask", "at": now(), "machine": "M", "host": "studio",
            "agent": { "id": "claude", "name": "Claude Code" },
            "session": { "id": "s-1", "name": "API" },
            "text": "Which of the two drafts?",
        });
        let runtime = tokio::runtime::Runtime::new().expect("a runtime");
        let sent = runtime.block_on(hand_over(&phone, &message, Some("c0ffee".to_owned()), 60));
        assert_eq!(sent, Ok(()));
        phone.address = "v1.nothing".to_owned();
        let refused = runtime.block_on(hand_over(&phone, &message, None, 60));
        println!("{refused:?}");
        assert!(matches!(refused, Err((Why::Gone, _))));
        phone.relay = "http://127.0.0.1:9".to_owned();
        let unreachable = runtime.block_on(hand_over(&phone, &message, None, 60));
        println!("{unreachable:?}");
        assert!(matches!(unreachable, Err((Why::Passes, _))));
    }

    #[test]
    fn what_a_relay_that_refuses_means() {
        // The address is of no use any more: the phone is forgotten.
        assert_eq!(refusal(410, &json!({ "error": "gone" })).0, Why::Gone);
        assert_eq!(refusal(410, &json!({ "error": "expired" })).0, Why::Gone);
        assert_eq!(refusal(400, &json!({ "error": "bad_address" })).0, Why::Gone);
        // Too much to do, there or at the push service: told again later.
        assert_eq!(
            refusal(429, &json!({ "error": "rate" })),
            (Why::Passes, "too many notifications at once".to_owned())
        );
        assert_eq!(
            refusal(502, &json!({ "error": "upstream", "reason": "BadDeviceToken" })),
            (Why::Passes, "the push service did not take it (BadDeviceToken)".to_owned())
        );
        // What is too long now is too long later.
        assert_eq!(refusal(400, &json!({ "error": "too_large" })).0, Why::Refused);
        // A relay that points elsewhere is not followed there: that is an answer like any
        // other, and never a reason to forget the phone.
        assert_eq!(refusal(302, &Value::Null), (Why::Refused, "the relay answered 302".to_owned()));
        // Nor is an answer that is too long to be the relay's, or no JSON.
        assert_eq!(refusal(500, &json!("gone")), (Why::Passes, "the relay answered 500".to_owned()));
    }

    #[test]
    fn a_long_answer_of_the_relay_is_not_read() {
        assert!(fits(0, 200));
        assert!(fits(RELAY_SAYS_MOST - 1, 1));
        assert!(!fits(RELAY_SAYS_MOST, 1));
        assert!(!fits(0, RELAY_SAYS_MOST + 1));
        assert!(!fits(usize::MAX, 2));
    }

    #[test]
    fn a_later_notification_takes_the_place_of_the_one_before() {
        let phone = device((true, true, 0), &[]);
        let one = collapse(&phone, "claude:s-1");
        assert_eq!(one, collapse(&phone, "claude:s-1"));
        assert_ne!(one, collapse(&phone, "claude:s-2"));
        assert_eq!(one.len(), 32);
        assert!(one.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!one.contains("s-1"));
    }

    #[test]
    fn a_phone_that_looks_at_a_pane_says_so_for_a_while() {
        let seen = |device: &str, pane: Option<&str>| {
            let args = json!({ "device": device, "pane": pane });
            futures_lite::future::block_on(op("push.seen", &args, None)).expect("answered");
        };
        seen("phone-a", Some("7"));
        assert!(looks_at("phone-a", "7"));
        assert!(!looks_at("phone-a", "8"));
        assert!(!looks_at("phone-b", "7"));
        seen("phone-a", None);
        assert!(!looks_at("phone-a", "7"));
    }
}
