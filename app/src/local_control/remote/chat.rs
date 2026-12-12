//! A Claude Code session as a conversation for a remote client.
//!
//! `chat.open` answers with the end of the session's history and then sends
//! every new item as an event, until `chat.close` or the end of the
//! connection. The session file is read, never written; see `transcript`.

use std::io::Read as _;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::ops::PaneRef;
use super::transcript::{self, History};
use super::{BridgeSpawner, OpError, OpResult, mirror, sessions};

/// How often the session file is looked at for new lines.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(300);

/// What a `chat.open` or `chat.close` request means: the session in a pane
/// (`tab`, and `pane` for one that is not the tab's active one), or a session
/// by its id or the start of it (`session`).
pub(super) enum Target {
    Pane(PaneRef),
    Session(String),
}

impl Target {
    pub fn from_args(args: &Value) -> Result<Self, OpError> {
        match args.get("session").and_then(Value::as_str) {
            Some(id) if transcript::valid_id(id) => Ok(Self::Session(id.to_owned())),
            Some(_) => Err(OpError::bad_request(
                "session: a session id or the start of one, 8 characters or more",
            )),
            None => Ok(Self::Pane(PaneRef::from_args(args)?)),
        }
    }

    /// The key of the subscription.
    pub fn key(&self) -> String {
        match self {
            Self::Pane(pane) => format!("chat:{}", pane.key()),
            Self::Session(id) => format!("chat:session:{id}"),
        }
    }
}

pub(super) async fn open(
    target: Target,
    key: String,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>), OpError> {
    // What the app knows about the pane: its shell and what it shows.
    let seen = match &target {
        Target::Session(_) => None,
        Target::Pane(pane) => {
            let pane = pane.clone();
            Some(
                spawner
                    .spawn(move |_, ctx| {
                        let terminal_view = pane.terminal_view(ctx)?;
                        let model =
                            terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
                        let model = model.lock();
                        let shell = model.shell_process_info().map(|info| info.pid);
                        Ok::<_, OpError>((shell, mirror::screen_rows(&model)))
                    })
                    .await
                    .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))??,
            )
        }
    };
    let found = tokio::task::spawn_blocking(move || {
        let home = dirs::home_dir().ok_or_else(|| OpError::new("unavailable", "no home folder"))?;
        let id = match (target, seen) {
            (Target::Session(id), _) => id,
            (Target::Pane(_), Some((shell, rows))) => sessions::resolve(
                shell,
                &rows,
                &sessions::records(&home),
                &sessions::processes(),
                sessions::tmux_location,
            )
            .ok_or_else(|| OpError::not_found("no Claude Code session was found in this pane"))?,
            (Target::Pane(_), None) => return Err(OpError::not_found("the pane is gone")),
        };
        let path = transcript::session_file(&home, &id)
            .ok_or_else(|| OpError::not_found("that session has no file on this Mac"))?;
        let history = transcript::history(&path).map_err(|err| {
            OpError::new(
                "unavailable",
                format!("the session file could not be read: {err}"),
            )
        })?;
        let session = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        Ok::<_, OpError>((session, history))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the session file could not be read"))??;
    let (session, mut history) = found;
    let answer = json!({
        "sub": key,
        "session": session,
        "items": std::mem::take(&mut history.items),
        "meta": history.meta.take(),
    });
    let task = tokio::spawn(follow(key, history, out_tx));
    Ok((answer, task))
}

async fn follow(key: String, mut history: History, out_tx: mpsc::Sender<String>) {
    let mut chunk = vec![0u8; 256 * 1024];
    loop {
        // The first look comes after the answer to `chat.open` has been queued.
        tokio::time::sleep(FOLLOW_INTERVAL).await;
        let mut items: Vec<Value> = Vec::new();
        loop {
            // A local file: the read returns at once.
            let Ok(count) = history.file.read(&mut chunk) else {
                return;
            };
            if count == 0 {
                break;
            }
            history.rest.extend_from_slice(&chunk[..count]);
            while let Some(end) = history.rest.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = history.rest.drain(..=end).collect();
                items.extend(history.reader.items(&line));
            }
        }
        if items.is_empty() {
            continue;
        }
        let event = json!({ "event": "chat", "sub": key, "items": items });
        if out_tx.send(event.to_string()).await.is_err() {
            return;
        }
    }
}

pub(super) fn closed(was_open: bool) -> OpResult {
    Ok(json!({ "was_open": was_open }))
}
