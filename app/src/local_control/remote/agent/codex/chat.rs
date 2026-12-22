//! A Codex conversation for `chat.open` and `chat.earlier`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::super::{OpError, OpResult};
use super::server::{self, Joined, Server};
use super::state::News;
use super::{data, items};

/// Items of the history a client is sent at first, and at a time later.
const HISTORY_ITEMS: usize = 160;
const EARLIER_ITEMS: usize = 120;
/// How many parts of the history are looked through for one item.
const ITEM_LOOKS: usize = 12;

const CONNECT_AGAIN: Duration = Duration::from_secs(2);

/// The earlier parts of an open conversation. The server marks a place with
/// a text of its own; a client gets a number for it.
pub(in super::super::super) struct Past {
    thread: String,
    places: Mutex<Vec<String>>,
}

impl Past {
    fn place(&self, cursor: &Value) -> Option<u64> {
        let cursor = cursor.as_str()?;
        let mut places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
        let at = places.iter().position(|known| known == cursor);
        let at = at.unwrap_or_else(|| {
            places.push(cursor.to_owned());
            places.len() - 1
        });
        Some(at as u64 + 1)
    }

    pub async fn earlier(&self, before: u64) -> OpResult {
        let cursor = usize::try_from(before)
            .ok()
            .and_then(|before| before.checked_sub(1))
            .and_then(|at| {
                let places = self.places.lock().unwrap_or_else(PoisonError::into_inner);
                places.get(at).cloned()
            })
            .ok_or_else(|| OpError::bad_request("before: not a place an answer gave"))?;
        let server = server::connect()
            .await
            .ok_or_else(|| OpError::new("unavailable", "Codex's server is not there"))?;
        let (items, next) = part(&server, &self.thread, Some(cursor), EARLIER_ITEMS).await?;
        Ok(json!({ "items": items, "earlier": self.place(&next) }))
    }

    /// The item `id` as the server has it, looked for from the end.
    pub async fn item(&self, id: &str) -> Result<Value, OpError> {
        let server = server::connect()
            .await
            .ok_or_else(|| OpError::new("unavailable", "Codex's server is not there"))?;
        let mut cursor = Value::Null;
        for _ in 0..ITEM_LOOKS {
            let mut params = json!({
                "threadId": self.thread, "limit": HISTORY_ITEMS, "sortDirection": "desc",
            });
            if cursor.is_string() {
                params["cursor"] = cursor;
            }
            let page = server.call("thread/items/list", params).await?;
            let found = data(&page)
                .iter()
                .map(|entry| &entry["item"])
                .find(|item| item["id"] == id);
            if let Some(item) = found {
                return Ok(item.clone());
            }
            cursor = page["nextCursor"].clone();
            if !cursor.is_string() {
                break;
            }
        }
        Err(OpError::not_found("that step is not in the conversation"))
    }
}

/// A part of the history, the oldest item first, and the server's mark for
/// the part before it.
async fn part(
    server: &Server,
    thread: &str,
    cursor: Option<String>,
    limit: usize,
) -> Result<(Vec<Value>, Value), OpError> {
    let mut entries = Vec::new();
    let mut cursor = json!(cursor);
    // The server may give fewer at a time than it was asked for.
    loop {
        let mut params = json!({
            "threadId": thread, "limit": limit - entries.len(), "sortDirection": "desc",
        });
        if cursor.is_string() {
            params["cursor"] = cursor;
        }
        let page = server.call("thread/items/list", params).await?;
        entries.extend_from_slice(data(&page));
        cursor = page["nextCursor"].clone();
        if !cursor.is_string() || data(&page).is_empty() || entries.len() >= limit {
            break;
        }
    }
    entries.reverse();
    Ok((items::history(&entries), cursor))
}

fn id(item: &Value) -> &str {
    item["id"].as_str().unwrap_or_default()
}

type Listening = (Arc<Server>, Joined, mpsc::UnboundedReceiver<News>);

async fn listen(thread: &str) -> Option<Listening> {
    let server = server::connect().await?;
    let joined = server.join(thread).await?;
    let news = server.state().get_mut(thread)?.listen();
    Some((server, joined, news))
}

/// `chat.open` for the conversation `thread`.
pub(in super::super::super) async fn open(
    thread: String,
    key: String,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>, Arc<Past>), OpError> {
    // Listened to first, so that nothing falls between the history and what
    // follows.
    let listening = listen(&thread).await;
    let past = Arc::new(Past {
        thread: thread.clone(),
        places: Mutex::default(),
    });
    let (items, next) = match &listening {
        Some((server, ..)) => part(server, &thread, None, HISTORY_ITEMS).await?,
        // Before its first message there is nothing to join.
        None => (Vec::new(), Value::Null),
    };
    let answer = json!({
        "sub": key,
        "session": thread,
        "items": items,
        "meta": null,
        "earlier": past.place(&next),
    });
    let known = items.iter().map(|item| id(item).to_owned()).collect();
    let task = tokio::spawn(follow(thread, key, known, listening, out_tx));
    Ok((answer, task, past))
}

/// What of `news` a client does not have yet.
fn new_items(known: &mut HashSet<String>, news: Vec<Value>) -> Vec<Value> {
    news.into_iter()
        .filter(|item| item["t"] == "done" || known.insert(id(item).to_owned()))
        .collect()
}

/// What a client is told after the conversation went on unheard, or back:
/// `now` is its end as the server has it.
fn caught_up(known: &mut HashSet<String>, now: Vec<Value>, back: bool) -> Vec<Value> {
    let mut told = Vec::new();
    if back {
        let last = now
            .iter()
            .rev()
            .find(|item| item["t"] != "done" && known.contains(id(item)));
        let after = last.map(|item| id(item).to_owned());
        told.push(json!({ "t": "rewind", "id": "reverted", "after": after }));
    }
    told.extend(new_items(known, now));
    told
}

async fn follow(
    thread: String,
    key: String,
    mut known: HashSet<String>,
    mut listening: Option<Listening>,
    out_tx: mpsc::Sender<String>,
) {
    loop {
        let items = match &mut listening {
            Some((server, _, news)) => match news.recv().await {
                Some(News::Items(items)) => new_items(&mut known, items),
                Some(News::Reverted) => match part(server, &thread, None, HISTORY_ITEMS).await {
                    Ok((now, _)) => caught_up(&mut known, now, true),
                    Err(_) => Vec::new(),
                },
                None => {
                    listening = None;
                    Vec::new()
                }
            },
            // Before the first message, or after the server was started again.
            None => {
                tokio::time::sleep(CONNECT_AGAIN).await;
                listening = listen(&thread).await;
                match &listening {
                    Some((server, ..)) => match part(server, &thread, None, HISTORY_ITEMS).await {
                        Ok((now, _)) => caught_up(&mut known, now, false),
                        Err(_) => Vec::new(),
                    },
                    None => Vec::new(),
                }
            }
        };
        if out_tx.is_closed() {
            return;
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
