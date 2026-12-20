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
//! Activities are kept in memory only: they last hours, not days, and the
//! phone ends one it finds finished when it is opened.

use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use super::devices;
use super::watch::Doing;

/// How many activities this Mac keeps at most, for all phones together.
const MOST: usize = 16;

/// A session idle for this many looks in a row has finished: an agent that
/// goes on with the next step is idle for a moment in between.
const IDLE_LOOKS: u8 = 2;

/// An activity whose session never started working is ended after this long
/// (milliseconds): the message did not get through, or the agent did nothing.
const NEVER_STARTED: u64 = 120_000;

const RELAY_ANSWERS: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Working,
    Asking,
    Done,
    Stopped,
}

impl Phase {
    fn word(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Asking => "asking",
            Self::Done => "done",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Activity {
    pub device: String,
    /// The session's id (the agent's own).
    pub session: String,
    pub relay: String,
    pub address: String,
    /// Milliseconds.
    pub expires: u64,
    pub since: u64,
    told: Phase,
    worked: bool,
    idle: u8,
}

/// What is to be told to one activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Tell {
    pub relay: String,
    pub address: String,
    pub end: bool,
    pub phase: Phase,
    pub alert: bool,
}

static ACTIVITIES: Mutex<Vec<Activity>> = Mutex::new(Vec::new());

/// `push.activity`: `{"device", "session", "relay", "address", "expires"}`,
/// or with `"address": null` to forget the activities of that phone for that
/// session.
pub(super) fn op(args: &Value, now: u64) -> Result<Value, String> {
    let device = args["device"]
        .as_str()
        .filter(|device| devices::is_id(device))
        .ok_or("device: the phone's id")?;
    let text = |name: &str| args[name].as_str().filter(|value| !value.is_empty() && value.len() <= 200);
    let key = text("session").ok_or("session: the session's id")?.to_owned();
    let mut all = ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner);
    all.retain(|activity| !(activity.device == device && activity.session == key));
    if args["address"].is_null() {
        return Ok(json!({}));
    }
    let relay = text("relay")
        .filter(|relay| devices::is_relay(relay))
        .ok_or("relay: an https address")?;
    let address = args["address"]
        .as_str()
        .filter(|address| address.starts_with("v1.") && address.len() <= 1300)
        .ok_or("address: what the relay gave the phone for the activity")?;
    let expires = args["expires"].as_u64().ok_or("expires: when the address runs out")?;
    all.retain(|activity| activity.expires > now);
    if all.len() >= MOST {
        all.remove(0);
    }
    all.push(Activity {
        device: device.to_owned(),
        session: key,
        relay: relay.trim_end_matches('/').to_owned(),
        address: address.to_owned(),
        expires,
        since: now,
        told: Phase::Working,
        worked: false,
        idle: 0,
    });
    Ok(json!({}))
}

/// Whether `device` has an activity for `session`: it is told there, and
/// needs no notification besides.
pub(super) fn covers(device: &str, session: &str) -> bool {
    ACTIVITIES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|activity| activity.device == device && activity.session == session)
}

pub(super) fn any() -> bool {
    !ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner).is_empty()
}

/// What the sessions do now (`(session id, doing)`), and what is to be told for it.
pub(super) fn look(sessions: &[(String, Option<Doing>)], now: u64) -> Vec<Tell> {
    let mut all = ACTIVITIES.lock().unwrap_or_else(PoisonError::into_inner);
    step(&mut all, sessions, now)
}

fn step(all: &mut Vec<Activity>, sessions: &[(String, Option<Doing>)], now: u64) -> Vec<Tell> {
    let mut tells = Vec::new();
    all.retain_mut(|activity| {
        if activity.expires <= now {
            return false;
        }
        let mut tell = |end: bool, phase: Phase, alert: bool| {
            tells.push(Tell {
                relay: activity.relay.clone(),
                address: activity.address.clone(),
                end,
                phase,
                alert,
            });
        };
        let doing = sessions.iter().find(|(key, _)| *key == activity.session).map(|(_, doing)| *doing);
        match doing {
            // The session went away: the tab was closed, the agent ended.
            None if now.saturating_sub(activity.since) > NEVER_STARTED || activity.worked => {
                tell(true, Phase::Stopped, false);
                false
            }
            None | Some(None) => true,
            Some(Some(Doing::Working)) => {
                activity.worked = true;
                activity.idle = 0;
                if activity.told != Phase::Working {
                    activity.told = Phase::Working;
                    tell(false, Phase::Working, false);
                }
                true
            }
            Some(Some(Doing::Asking)) => {
                activity.worked = true;
                activity.idle = 0;
                if activity.told != Phase::Asking {
                    activity.told = Phase::Asking;
                    tell(false, Phase::Asking, true);
                }
                true
            }
            Some(Some(Doing::Idle)) => {
                activity.idle = activity.idle.saturating_add(1);
                let finished = activity.worked && activity.idle >= IDLE_LOOKS;
                let never = !activity.worked && now.saturating_sub(activity.since) > NEVER_STARTED;
                if finished || never {
                    tell(true, Phase::Done, finished);
                    return false;
                }
                true
            }
        }
    });
    tells
}

/// Hands one update to the relay. An address the relay no longer takes is
/// forgotten.
pub(super) async fn send(tell: Tell, now: u64) {
    let body = json!({
        "to": tell.address,
        "activity": {
            "event": if tell.end { "end" } else { "update" },
            "phase": tell.phase.word(),
            "at": now / 1000,
            "alert": tell.alert,
        },
    });
    static CLIENT: OnceLock<http_client::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(http_client::Client::new_external);
    let sent = client
        .post(format!("{}/v1/send", tell.relay))
        .timeout(RELAY_ANSWERS)
        .json(&body)
        .send()
        .await;
    match sent {
        Ok(response) if response.status().as_u16() == 200 => {}
        Ok(response) => {
            let status = response.status().as_u16();
            log::info!("a Live Activity was not told: the relay answered {status}");
            if status == 410 || status == 400 {
                ACTIVITIES
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .retain(|activity| activity.address != tell.address);
            }
        }
        Err(_) => log::info!("a Live Activity was not told: the relay could not be reached"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(session: &str, at: u64) -> Activity {
        Activity {
            device: "phone".to_owned(),
            session: session.to_owned(),
            relay: "https://push.example".to_owned(),
            address: "v1.a".to_owned(),
            expires: at + 3_600_000,
            since: at,
            told: Phase::Working,
            worked: false,
            idle: 0,
        }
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
    fn an_activity_whose_session_never_starts_or_goes_away_ends() {
        let mut all = vec![started("s", 0), started("t", 0)];
        let idle = vec![("s".to_owned(), Some(Doing::Idle))];
        assert!(step(&mut all, &idle, 60_000).is_empty());
        let tells = step(&mut all, &idle, 130_000);
        // s never worked: ended without an alert; t is nowhere: stopped.
        assert_eq!(told(&tells), vec![(true, Phase::Done, false), (true, Phase::Stopped, false)]);
        assert!(all.is_empty());
        let mut all = vec![started("s", 0)];
        all[0].expires = 1_000;
        assert!(step(&mut all, &idle, 2_000).is_empty());
        assert!(all.is_empty());
    }

    #[test]
    fn a_phone_hands_over_an_activity_and_takes_it_back() {
        let args = json!({ "device": "phone-x", "session": "s-9",
            "relay": "https://push.example/", "address": "v1.abc", "expires": 9_000_000u64 });
        op(&args, 1_000).expect("taken");
        assert!(covers("phone-x", "s-9"));
        assert!(!covers("phone-y", "s-9"));
        assert!(op(&json!({ "device": "phone-x", "session": "s-9", "relay": "file:///x",
            "address": "v1.abc", "expires": 1 }), 1_000).is_err());
        op(&json!({ "device": "phone-x", "session": "s-9", "address": null }), 1_000).expect("forgotten");
        assert!(!covers("phone-x", "s-9"));
    }
}
