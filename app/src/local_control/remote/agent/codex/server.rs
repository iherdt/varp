//! The connection to Codex's own server.
//!
//! Every Codex terminal on a Mac talks to one server in the background, over
//! a socket in Codex's folder: one JSON-RPC message per WebSocket frame. The
//! server takes more than one client, so this app joins as another one. It
//! never starts that server: without it there is nothing to see here.
//!
//! What the server says is kept in [`State`]. Of every conversation it tells
//! name and status; steps, tokens and questions only to clients that joined
//! that conversation ([`Server::join`]).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot};
use websocket::tungstenite::Message;

use super::super::super::OpError;
use super::state::State;

const CONNECT_WITHIN: Duration = Duration::from_secs(3);
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// A connection nobody used for this long is closed.
const IDLE: Duration = Duration::from_secs(60);

/// Sent for every word and every line of output, and not used here.
const NOT_WANTED: [&str; 8] = [
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/textDelta",
    "item/reasoning/summaryTextDelta",
    "item/commandExecution/outputDelta",
    "item/fileChange/outputDelta",
    "turn/diff/updated",
    "turn/moderationMetadata",
];

pub(super) struct Server {
    shared: Arc<Shared>,
    task: tokio::task::AbortHandle,
}

struct Shared {
    state: Mutex<State>,
    out: mpsc::UnboundedSender<String>,
    waiting: Mutex<HashMap<u64, oneshot::Sender<Result<Value, OpError>>>>,
    next: AtomicU64,
    open: AtomicBool,
    used: Mutex<Instant>,
    /// How often each conversation was joined here: it is left with the last.
    joined: tokio::sync::Mutex<()>,
    joins: Mutex<HashMap<String, usize>>,
}

/// The runtime connections live on: the bridge's.
static RUNTIME: Mutex<Option<Handle>> = Mutex::new(None);

static CURRENT: tokio::sync::Mutex<Option<Arc<Server>>> = tokio::sync::Mutex::const_new(None);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(in super::super::super) fn live_on(runtime: Handle) {
    *lock(&RUNTIME) = Some(runtime);
}

pub(in super::super::super) fn runtime() -> Option<Handle> {
    lock(&RUNTIME).clone()
}

fn socket() -> Option<PathBuf> {
    let folder = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(dirs::home_dir()?.join(".codex")))?;
    // A link to a path short enough for a socket.
    std::fs::canonicalize(folder.join("app-server-control/app-server-control.sock")).ok()
}

/// The connection, opened when there is none.
pub(super) async fn connect() -> Option<Arc<Server>> {
    let mut current = CURRENT.lock().await;
    if let Some(server) = current.as_ref().filter(|server| server.is_open()) {
        *lock(&server.shared.used) = Instant::now();
        return Some(server.clone());
    }
    *current = None;
    let path = socket()?;
    let server = runtime()?
        .spawn(async move {
            let server = tokio::time::timeout(CONNECT_WITHIN, Server::open(path))
                .await
                .ok()??;
            server.greet().await?;
            let server = Arc::new(server);
            tokio::spawn(close_when_idle(Arc::downgrade(&server)));
            Some(server)
        })
        .await
        .ok()??;
    *current = Some(server.clone());
    Some(server)
}

async fn close_when_idle(server: Weak<Server>) {
    loop {
        tokio::time::sleep(IDLE / 3).await;
        let mut current = CURRENT.lock().await;
        let Some(server) = server.upgrade() else {
            return;
        };
        // `CURRENT` and this look.
        let unused = Arc::strong_count(&server) <= 2
            && lock(&server.shared.used).elapsed() > IDLE
            && lock(&server.shared.joins).is_empty();
        if unused || !server.is_open() {
            if current
                .as_ref()
                .is_some_and(|known| Arc::ptr_eq(known, &server))
            {
                *current = None;
            }
            return;
        }
    }
}

/// Marks the connection as gone however its task ends.
struct Closing(Arc<Shared>);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.open.store(false, Ordering::Release);
        // Whoever waits for an answer or for items learns that none comes.
        lock(&self.0.waiting).clear();
        lock(&self.0.state).close();
    }
}

impl Server {
    /// Opens the connection at `path`.
    pub(super) async fn open(path: PathBuf) -> Option<Self> {
        let stream = UnixStream::connect(&path).await.ok()?;
        let (socket, _) = websocket::client_async("ws://localhost/", stream)
            .await
            .map_err(|err| log::info!("Codex's server did not take the connection: {err}"))
            .ok()?;
        let (mut sink, mut source) = socket.split();
        let (out, mut lines) = mpsc::unbounded_channel::<String>();
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            out,
            waiting: Mutex::default(),
            next: AtomicU64::new(1),
            open: AtomicBool::new(true),
            used: Mutex::new(Instant::now()),
            joined: tokio::sync::Mutex::new(()),
            joins: Mutex::default(),
        });
        let closing = Closing(shared.clone());
        let task = tokio::spawn(async move {
            let closing = closing;
            loop {
                tokio::select! {
                    line = lines.recv() => {
                        let Some(line) = line else { return };
                        if sink.send(Message::text(line)).await.is_err() {
                            return;
                        }
                    }
                    message = source.next() => match message {
                        Some(Ok(Message::Text(text))) => closing.0.take(text.as_str()),
                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    }
                }
            }
        })
        .abort_handle();
        Some(Self { shared, task })
    }

    /// Says who this is, and asks for what is there already.
    pub(super) async fn greet(&self) -> Option<()> {
        self.call(
            "initialize",
            json!({
                "clientInfo": { "name": "varp", "title": "Varp", "version": env!("CARGO_PKG_VERSION") },
                "capabilities": { "experimentalApi": true, "optOutNotificationMethods": NOT_WANTED },
            }),
        )
        .await
        .ok()?;
        self.shared.send(&json!({ "method": "initialized" }));
        let loaded = self.call("thread/loaded/list", json!({})).await.ok()?;
        for id in loaded["data"].as_array().into_iter().flatten() {
            if let Some(id) = id.as_str() {
                self.shared.learn(id.to_owned()).await;
            }
        }
        // Not waited for: without them only the limits and the choices are missing.
        let shared = self.shared.clone();
        tokio::spawn(async move {
            if let Ok(models) = shared.call("model/list", json!({})).await {
                lock(&shared.state).models(&models);
            }
            if let Ok(limits) = shared.call("account/rateLimits/read", json!({})).await {
                lock(&shared.state).limits(&limits["rateLimits"]);
            }
        });
        Some(())
    }

    pub(super) fn is_open(&self) -> bool {
        self.shared.open.load(Ordering::Acquire)
    }

    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.shared.state)
    }

    pub(super) async fn call(&self, method: &str, params: Value) -> Result<Value, OpError> {
        self.shared.call(method, params).await
    }

    /// The answer to a question the server asked.
    pub(super) fn answer(&self, id: &Value, result: Value) {
        self.shared.send(&json!({ "id": id, "result": result }));
    }

    /// Takes part in a conversation until the answer is dropped. A
    /// conversation cannot be joined before its first message.
    pub(super) async fn join(&self, thread: &str) -> Option<Joined> {
        let _one_at_a_time = self.shared.joined.lock().await;
        if !lock(&self.shared.joins).contains_key(thread) {
            let resumed = self
                .call(
                    "thread/resume",
                    json!({ "threadId": thread, "excludeTurns": true }),
                )
                .await
                .ok()?;
            lock(&self.shared.state).resumed(thread, &resumed);
            lock(&self.shared.joins).insert(thread.to_owned(), 0);
            if resumed["thread"]["status"]["type"] == "active" {
                // What is under way was announced before this client came.
                let last = json!({
                    "threadId": thread, "limit": 1, "sortDirection": "desc", "itemsView": "full",
                });
                if let Ok(turns) = self.call("thread/turns/list", last).await {
                    lock(&self.shared.state).under_way(thread, &turns["data"][0]);
                }
            }
        }
        *lock(&self.shared.joins)
            .entry(thread.to_owned())
            .or_default() += 1;
        Some(Joined {
            shared: self.shared.clone(),
            thread: thread.to_owned(),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Taking part in a conversation.
pub(super) struct Joined {
    shared: Arc<Shared>,
    thread: String,
}

impl Drop for Joined {
    fn drop(&mut self) {
        let mut joins = lock(&self.shared.joins);
        let left = match joins.get_mut(&self.thread) {
            Some(count) => {
                *count = count.saturating_sub(1);
                *count == 0
            }
            None => false,
        };
        if left {
            joins.remove(&self.thread);
            let id = self.shared.next.fetch_add(1, Ordering::Relaxed);
            self.shared.send(&json!({
                "id": id, "method": "thread/unsubscribe", "params": { "threadId": self.thread },
            }));
        }
    }
}

impl Shared {
    fn send(&self, message: &Value) {
        let _ = self.out.send(message.to_string());
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, OpError> {
        let gone = || OpError::new("unavailable", "Codex's server went away");
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tell, told) = oneshot::channel();
        lock(&self.waiting).insert(id, tell);
        if !self.open.load(Ordering::Acquire) {
            lock(&self.waiting).remove(&id);
            return Err(gone());
        }
        self.send(&json!({ "id": id, "method": method, "params": params }));
        match tokio::time::timeout(ANSWER_WITHIN, told).await {
            Ok(answer) => answer.map_err(|_| gone())?,
            Err(_) => {
                lock(&self.waiting).remove(&id);
                Err(OpError::new("unavailable", "Codex's server did not answer"))
            }
        }
    }

    /// One message of the server.
    fn take(self: &Arc<Self>, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some(method) = message["method"].as_str() else {
            let waiting = message["id"]
                .as_u64()
                .and_then(|id| lock(&self.waiting).remove(&id));
            if let Some(waiting) = waiting {
                let _ = waiting.send(match message.get("error") {
                    Some(error) => Err(OpError::new(
                        "unavailable",
                        format!(
                            "Codex: {}",
                            error["message"].as_str().unwrap_or("it did not work")
                        ),
                    )),
                    None => Ok(message["result"].clone()),
                });
            }
            return;
        };
        let unknown = lock(&self.state).take(method, message.get("id"), &message["params"]);
        if let Some(thread) = unknown {
            let shared = self.clone();
            tokio::spawn(async move { shared.learn(thread).await });
        }
    }

    async fn learn(&self, thread: String) {
        if let Ok(read) = self
            .call("thread/read", json!({ "threadId": thread }))
            .await
        {
            lock(&self.state).thread(&read["thread"]);
        }
    }
}
