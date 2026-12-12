//! A Claude Code session as a conversation for a remote client.
//!
//! `chat.open` answers with the end of the session's history and then sends
//! every new item as an event, until `chat.close` or the end of the
//! connection. The session file is read, never written; see `transcript`.

use std::io::Read as _;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::transcript::{self, History};
use super::{OpError, OpResult};

/// How often the session file is looked at for new lines.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(300);

/// The key of the subscription a `chat.open` or `chat.close` request means.
pub(super) fn key(args: &Value) -> Result<String, OpError> {
    let (name, id) = target(args)?;
    Ok(format!("chat:{}", name.or(id).unwrap_or_default()))
}

fn target(args: &Value) -> Result<(Option<String>, Option<String>), OpError> {
    let text = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    };
    let name = text("name");
    let id = text("id");
    if name.is_none() && id.is_none() {
        return Err(OpError::bad_request("give the session's name or id"));
    }
    if name.is_some_and(|name| !transcript::valid_name(name)) {
        return Err(OpError::bad_request("name: letters, digits, . _ - only"));
    }
    if id.is_some_and(|id| !transcript::valid_id(id)) {
        return Err(OpError::bad_request(
            "id: the start of a session id, 8 characters or more",
        ));
    }
    Ok((name.map(str::to_owned), id.map(str::to_owned)))
}

pub(super) async fn open(
    args: &Value,
    key: String,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>), OpError> {
    let (name, id) = target(args)?;
    let found = tokio::task::spawn_blocking(move || {
        let home = dirs::home_dir().ok_or_else(|| OpError::new("unavailable", "no home folder"))?;
        let path = transcript::session_file(&home, name.as_deref(), id.as_deref())
            .ok_or_else(|| OpError::not_found("no Claude Code session with that name or id"))?;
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
