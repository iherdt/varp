//! What a coding agent in a pane says about itself, in one format for every
//! agent.
//!
//! A remote client draws an agent's tab: its name, what it is doing, its
//! model, how full its context is, how much of the account's limits is used,
//! and the buttons that make sense for it. None of that may depend on which
//! agent it is, or on a status line somebody set up. So this app is the only
//! place that knows agents: an adapter per agent (`claude`) reads what that
//! agent itself records and answers with a [`Snapshot`].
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

pub(super) mod addon;
mod claude;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::ops::PaneRef;
use super::{BridgeSpawner, OpError, OpResult, chat};

/// Version of [`Snapshot`]. New fields may come without a new version;
/// a client leaves out what it does not know.
const FORMAT_VERSION: u32 = 1;

/// How often a followed agent is looked at.
const LOOK_INTERVAL: Duration = Duration::from_secs(1);

/// Every how many looks the pane is searched again for the session in it: it
/// may have ended, or another one may have been started.
const FIND_EVERY: u32 = 4;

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
    /// What a client can do with this agent.
    pub can: Vec<&'static str>,
    pub choices: Choices,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Kind {
    pub id: &'static str,
    pub name: &'static str,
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
    pub id: &'static str,
    pub name: &'static str,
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
    let (found, snapshot) = look(find(&pane, &spawner).await?).await;
    let answer = json!({ "sub": key, "agent": snapshot });
    let task = tokio::spawn(follow(pane, key, found, snapshot, spawner, out_tx));
    Ok((answer, task))
}

/// The session in the pane, as far as it is known.
type Found = Option<claude::Found>;

async fn find(pane: &PaneRef, spawner: &BridgeSpawner) -> Result<Found, OpError> {
    let (shell, rows) = chat::seen(pane, spawner).await?;
    Ok(
        tokio::task::spawn_blocking(move || claude::find(shell, &rows))
            .await
            .ok()
            .flatten(),
    )
}

/// Reads the snapshot of a session; gives the session back with what was
/// learned about its files.
async fn look(found: Found) -> (Found, Option<Snapshot>) {
    let Some(mut found) = found else {
        return (None, None);
    };
    tokio::task::spawn_blocking(move || {
        let snapshot = found.snapshot();
        (Some(found), snapshot)
    })
    .await
    .unwrap_or_default()
}

async fn follow(
    pane: PaneRef,
    key: String,
    mut found: Found,
    mut sent: Option<Snapshot>,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) {
    let mut looks = 0;
    loop {
        tokio::time::sleep(LOOK_INTERVAL).await;
        looks += 1;
        if looks % FIND_EVERY == 0 {
            // The pane is gone, or the app closes: nothing more to say.
            let Ok(now) = find(&pane, &spawner).await else {
                return;
            };
            found = claude::carried_on(found, now);
        }
        let (kept, snapshot) = look(found).await;
        found = kept;
        if snapshot == sent {
            continue;
        }
        let event = json!({ "event": "agent", "sub": key, "data": { "agent": snapshot } });
        sent = snapshot;
        if out_tx.send(event.to_string()).await.is_err() {
            return;
        }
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
        let addon = addon::Addon::new(&home);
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
