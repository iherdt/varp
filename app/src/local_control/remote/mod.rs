//! Remote bridge (fork): one owner-only Unix socket that a phone app talks to
//! through an SSH session.
//!
//! Warp's local control (`super`) is a loopback HTTP listener for one-shot
//! actions. A phone needs three more things: a connection that stays open,
//! the contents of a terminal pane as a live stream, and keystrokes sent to
//! the program running in a pane. This module adds them without opening a
//! network port. The transport is SSH: the client logs in to the Mac as the
//! user and connects stdin/stdout to this socket (for example with
//! `nc -U <socket>`), so encryption and the identity of the caller come from
//! `sshd`.
//!
//! Wire format: one JSON object per line in each direction.
//!
//! ```text
//! request   {"id": 7, "op": "state"}
//! response  {"id": 7, "ok": true, "data": {...}}
//! error     {"id": 7, "ok": false, "error": {"code": "...", "message": "..."}}
//! event     {"event": "output", "sub": "...", "data": "<base64>"}
//! event     {"event": "chat", "sub": "chat:...", "items": [...]}
//! ```
//!
//! Security boundary: the socket is mode 0600 and every connection is checked
//! against the kernel-reported peer UID, exactly like the credential broker in
//! `super`. Anything that can connect already runs as the user. The bridge is
//! only up while Warp Control is compiled in and enabled in Settings > Scripting.
//!
//! Three things reach beyond the terminal. `agent.open` says what the agent in
//! a pane is doing and how full it is, in one format for every agent (`agent`). `chat.open` finds the Claude Code
//! session that runs in a pane (`sessions`), reads that session's own file
//! and sends it as a conversation, so a client can show an
//! agent's tab as messages instead of a grid of characters (`chat`,
//! `transcript`). `file.put` stores a file the client hands over, for example
//! a photo for a message (`files`).
//!
//! Unlike the upstream catalog, this surface can type into a running program
//! and run a command. That is the point of it, and it is why it stays behind
//! the same protected setting and never listens on the network.

pub(crate) mod agent;
mod chat;
mod closing;
mod far;
mod files;
pub(crate) mod keeper;
pub(crate) mod kept;
pub(crate) mod layouts;
mod mirror;
mod named;
mod ops;
pub(crate) mod phone;
mod pictures;
mod previews;
mod push;
mod sessions;
pub(crate) mod shown;
pub(crate) mod state;
mod steps;
mod transcript;
pub(crate) mod update;

use std::collections::HashMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use warp_core::channel::ChannelState;
use warpui::{Entity, ModelContext, ModelSpawner, SingletonEntity};

use super::LocalControlBridge;

/// Version of the wire format. The client sends the versions it speaks in
/// `hello`; the bridge answers with this one and its list of operations.
pub(super) const REMOTE_PROTOCOL_VERSION: u32 = 1;

/// Requests longer than this are refused and the connection is closed.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Lines waiting to be written to one client. A client that falls this far
/// behind loses its pane subscriptions and has to subscribe again.
const OUTBOUND_QUEUE_LINES: usize = 1024;

/// How often a watching client's view of the tab list is compared with the app.
const WATCH_INTERVAL: Duration = Duration::from_millis(750);

pub(super) type BridgeSpawner = ModelSpawner<LocalControlBridge>;

#[derive(Debug, Deserialize)]
pub(super) struct Request {
    #[serde(default)]
    pub id: Value,
    pub op: String,
    #[serde(default)]
    pub args: Value,
}

/// An error a client can act on.
#[derive(Debug)]
pub(super) struct OpError {
    pub code: &'static str,
    pub message: String,
}

impl OpError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new("bad_request", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message)
    }
}

pub(super) type OpResult = Result<Value, OpError>;

fn response_line(id: &Value, result: OpResult) -> String {
    let value = match result {
        Ok(data) => json!({ "id": id, "ok": true, "data": data }),
        Err(error) => json!({
            "id": id,
            "ok": false,
            "error": { "code": error.code, "message": error.message },
        }),
    };
    value.to_string()
}

/// Owns the runtime of the bridge (the phone server, notifications) and the socket that
/// programs on this Mac use, which is open only while Settings > Scripting allows it.
pub struct RemoteBridgeServer {
    runtime: Option<tokio::runtime::Runtime>,
    socket_path: Option<PathBuf>,
    socket_task: Option<tokio::task::AbortHandle>,
}

impl Entity for RemoteBridgeServer {
    type Event = ();
}

impl SingletonEntity for RemoteBridgeServer {}

impl RemoteBridgeServer {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        let mut server = Self {
            runtime: None,
            socket_path: None,
            socket_task: None,
        };
        crate::settings::keep_scripting_on_from_before(ctx);
        server.refresh_for_settings(ctx);
        agent::reports::start(ctx);
        ctx.subscribe_to_model(
            &crate::settings::LocalControlSettings::handle(ctx),
            |server, _, _, ctx| server.refresh_for_settings(ctx),
        );
        server
    }

    fn refresh_for_settings(&mut self, ctx: &mut ModelContext<Self>) {
        // In Varp (no Warp servers) the phone's bridge is Remote Control's, and stays
        // up when Settings > Scripting turns the varpctrl command off: phones still
        // get in only when paired, and are removed in Settings > Remote Control.
        let scripting = crate::settings::LocalControlSettings::as_ref(ctx).is_enabled();
        let enabled = super::permissions::warp_control_cli_enabled()
            && (scripting || !ChannelState::has_warp_server());
        match (enabled, self.runtime.is_some()) {
            (true, false) => {
                if let Err(error) = self.start(ctx) {
                    log::warn!("remote bridge did not start: {error}");
                }
            }
            (false, true) => self.stop(),
            _ => {}
        }
        // Programs on this Mac reach the bridge through the socket only while Scripting
        // is on. Phones do not use it: the phone server serves them in this process.
        if self.runtime.is_some() {
            let spawner = LocalControlBridge::handle(ctx).update(ctx, |_, ctx| ctx.spawner());
            if scripting {
                if let Err(error) = self.open_socket(spawner) {
                    log::warn!("remote bridge socket not opened: {error}");
                }
            } else {
                self.close_socket();
            }
        }
    }

    fn stop(&mut self) {
        self.close_socket();
        phone::shutdown();
        // Not waited for: a call to another machine may still be on its way.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        log::info!("remote bridge stopped");
    }

    fn close_socket(&mut self) {
        if let Some(task) = self.socket_task.take() {
            task.abort();
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
            log::info!("remote bridge socket closed");
        }
    }

    fn open_socket(&mut self, spawner: BridgeSpawner) -> Result<(), String> {
        let Some(runtime) = self.runtime.as_ref() else {
            return Ok(());
        };
        if self
            .socket_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return Ok(());
        }
        let socket_path = socket_path();
        let dir = socket_path
            .parent()
            .ok_or_else(|| "socket path has no parent".to_owned())?;
        std::fs::create_dir_all(dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
        std::fs::set_permissions(dir, Permissions::from_mode(0o700))
            .map_err(|err| format!("protect {}: {err}", dir.display()))?;
        if socket_path.exists() {
            std::fs::remove_file(&socket_path)
                .map_err(|err| format!("remove stale socket: {err}"))?;
        }

        let listener = {
            let _guard = runtime.enter();
            tokio::net::UnixListener::bind(&socket_path)
                .map_err(|err| format!("bind {}: {err}", socket_path.display()))?
        };
        std::fs::set_permissions(&socket_path, Permissions::from_mode(0o600))
            .map_err(|err| format!("protect socket: {err}"))?;
        self.socket_task = Some(runtime.spawn(accept_loop(listener, spawner)).abort_handle());
        log::info!("remote bridge listening on {}", socket_path.display());
        self.socket_path = Some(socket_path);
        Ok(())
    }

    fn start(&mut self, ctx: &mut ModelContext<Self>) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_io()
            .enable_time()
            .thread_name("remote-bridge")
            .build()
            .map_err(|err| format!("create runtime: {err}"))?;
        let spawner = LocalControlBridge::handle(ctx).update(ctx, |_, ctx| ctx.spawner());
        agent::codex::server::live_on(runtime.handle().clone());
        push::start(runtime.handle(), spawner.clone());
        // Varp: once a day, whether a new version is out (see `update`).
        update::start(runtime.handle(), spawner.clone());
        // The phone's own way in (Varp; see `phone`).
        phone::start(runtime.handle(), spawner);
        log::info!("remote bridge started");
        self.runtime = Some(runtime);
        Ok(())
    }
}

impl Drop for RemoteBridgeServer {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        if let Some(path) = self.socket_path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `~/.varp/local-control/remote-<channel>.sock`, next to the discovery
/// records, so one directory holds everything local control publishes.
fn socket_path() -> PathBuf {
    let channel = ChannelState::channel().to_string().to_lowercase();
    ::local_control::discovery_dir().join(format!("remote-{channel}.sock"))
}

async fn accept_loop(listener: tokio::net::UnixListener, spawner: BridgeSpawner) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let spawner = spawner.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(stream, spawner).await {
                log::debug!("remote bridge connection ended: {error}");
            }
        });
    }
}

/// What one client follows. Requests that take a while are answered while the client goes on
/// (see [`later`]), so this is shared with them. It is held only to look something up or to
/// put something down, never while anything is waited for.
#[derive(Default)]
struct Open {
    subscriptions: HashMap<String, tokio::task::JoinHandle<()>>,
    /// Where the files of the conversations are that this client has open.
    chats: HashMap<String, chat::Source>,
    /// The client has gone: what opens from now on is closed at once.
    gone: bool,
}

type Opened = Arc<Mutex<Open>>;

fn opened(open: &Opened) -> MutexGuard<'_, Open> {
    open.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key under which the `push.` requests of a client wait for each other.
const PUSH: &str = "push";

/// Everything one client has running besides plain requests.
#[derive(Default)]
struct ConnectionTasks {
    open: Opened,
    /// The last of the requests that are answered one after the other while the client goes
    /// on, by what they are about: the key of a subscription, or [`PUSH`].
    pending: HashMap<String, tokio::task::JoinHandle<()>>,
    watch: Option<tokio::task::JoinHandle<()>>,
    /// Panes this client asked to use its own size. They get their size back
    /// when the client says so or goes away.
    resized: HashMap<String, ops::PaneRef>,
    /// Files this client has begun to send.
    uploads: HashMap<String, files::Upload>,
    /// The look for the sessions the panes show, while it runs.
    sessions: Option<tokio::task::JoinHandle<()>>,
    /// Asked again while that look ran: it looks once more when it is done.
    sessions_again: Arc<AtomicBool>,
}

impl ConnectionTasks {
    /// Starts `work` and answers the request `id` with what comes of it, while the client goes
    /// on. What was started before under the same `key` is finished first: requests about one
    /// thing (a conversation that is opened, then closed) keep their order, and nothing else
    /// waits for them.
    fn after_the_last<W>(&mut self, key: &str, id: Value, out_tx: &mpsc::Sender<String>, work: W)
    where
        W: std::future::Future<Output = OpResult> + Send + 'static,
    {
        self.pending.retain(|_, task| !task.is_finished());
        let before = self.pending.remove(key);
        let out_tx = out_tx.clone();
        let task = tokio::spawn(async move {
            if let Some(before) = before {
                let _ = before.await;
            }
            let result = work.await;
            let _ = out_tx.send(response_line(&id, result)).await;
        });
        self.pending.insert(key.to_owned(), task);
    }
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        for (key, task) in self.pending.drain() {
            // What a phone registered for notifications is put down also when the phone has
            // gone meanwhile. Nothing else is of use without the client.
            if key != PUSH {
                task.abort();
            }
        }
        {
            let mut open = opened(&self.open);
            open.gone = true;
            for (_, task) in open.subscriptions.drain() {
                task.abort();
            }
            open.chats.clear();
        }
        if let Some(task) = self.watch.take() {
            task.abort();
        }
        if let Some(task) = self.sessions.take() {
            task.abort();
        }
        files::discard(&mut self.uploads);
    }
}

/// `chat.open`, when its turn has come.
async fn chat_open(
    args: Value,
    open: Opened,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> OpResult {
    let target = chat::Target::from_args(&args)?;
    let key = target.key();
    {
        let mut open = opened(&open);
        if let Some(task) = open.subscriptions.remove(&key) {
            task.abort();
        }
        open.chats.remove(&key);
    }
    let (answer, task, source) = chat::open(target, key.clone(), spawner, out_tx).await?;
    let mut open = opened(&open);
    if open.gone {
        task.abort();
    } else {
        open.subscriptions.insert(key.clone(), task);
        open.chats.insert(key, source);
    }
    Ok(answer)
}

/// `agent.open`, when its turn has come.
async fn agent_open(
    args: Value,
    open: Opened,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> OpResult {
    let (pane, key) = agent::key(&args)?;
    let before = opened(&open).subscriptions.remove(&key);
    if let Some(task) = before {
        task.abort();
    }
    let (answer, task) = agent::open(pane, key.clone(), spawner, out_tx).await?;
    let mut open = opened(&open);
    if open.gone {
        task.abort();
    } else {
        open.subscriptions.insert(key, task);
    }
    Ok(answer)
}

/// `chat.close` and `agent.close`: ends what is followed under `key`.
fn close(open: &Opened, key: &str) -> OpResult {
    let mut open = opened(open);
    open.chats.remove(key);
    let was_open = match open.subscriptions.remove(key) {
        Some(task) => {
            task.abort();
            true
        }
        None => false,
    };
    chat::closed(was_open)
}

/// What became of a request that was looked at by [`later`].
enum Later {
    /// It was started, and is answered when it is done.
    Started,
    /// It is answered now, with this.
    Answered(OpResult),
    /// It is none of these: answered in line, as it comes.
    No(Request),
}

/// Starts what may take a while and lets the client go on meanwhile: a conversation or an
/// agent that is looked for (another machine may have to answer), a part of a conversation
/// that is read, a file that is passed on to another machine, what the relay is asked. Each
/// answer carries the id of its request, so a client tells them apart in whatever order they
/// come. One slow request must not keep a phone's whole connection waiting.
///
/// What a person types stays in line and so in order (`pane.write`, `pane.run`, keys, and
/// `pane.detach`, which presses keys too), and so do the pieces of a file: only the last
/// step of `file.put`, passing the stored file on, is waited for here.
fn later(
    request: Request,
    spawner: &BridgeSpawner,
    out_tx: &mpsc::Sender<String>,
    tasks: &mut ConnectionTasks,
    phone: Option<&str>,
) -> Later {
    let id = request.id.clone();
    // Its own copy of the name: the request itself goes along with what is started.
    let op = request.op.clone();
    match op.as_str() {
        "agent.do" => {
            // Takes as long as the agent's screen does, and the client goes on
            // meanwhile. It is finished also when the client goes away: not
            // left in the middle of a menu.
            let (spawner, out_tx) = (spawner.clone(), out_tx.clone());
            tokio::spawn(async move {
                let result = agent::do_op(&request.args, spawner).await;
                let _ = out_tx.send(response_line(&id, result)).await;
            });
        }
        "chat.picture" | "chat.file" | "chat.step" | "chat.earlier" => {
            // Read meanwhile: the conversation it stands in goes on.
            let source = chat::Target::from_args(&request.args)
                .map(|target| opened(&tasks.open).chats.get(&target.key()).cloned());
            let out_tx = out_tx.clone();
            tokio::spawn(async move {
                let result = match source {
                    Ok(Some(source)) => match request.op.as_str() {
                        "chat.file" => previews::file(source, request.args).await,
                        "chat.step" => steps::step(source, request.args).await,
                        "chat.earlier" => chat_earlier(source, &request.args).await,
                        _ => pictures::picture(source, request.args).await,
                    },
                    Ok(None) => Err(OpError::not_found(
                        "that conversation is not open: chat.open comes first",
                    )),
                    Err(err) => Err(err),
                };
                let _ = out_tx.send(response_line(&id, result)).await;
            });
        }
        "chat.open" | "chat.close" => {
            let key = match chat::Target::from_args(&request.args) {
                Ok(target) => target.key(),
                Err(error) => return Later::Answered(Err(error)),
            };
            let (open, spawner, sender) = (tasks.open.clone(), spawner.clone(), out_tx.clone());
            let closes = key.clone();
            tasks.after_the_last(&key, id, out_tx, async move {
                match request.op.as_str() {
                    "chat.open" => chat_open(request.args, open, spawner, sender).await,
                    _ => close(&open, &closes),
                }
            });
        }
        "agent.open" | "agent.close" => {
            let key = match agent::key(&request.args) {
                Ok((_, key)) => key,
                Err(error) => return Later::Answered(Err(error)),
            };
            let (open, spawner, sender) = (tasks.open.clone(), spawner.clone(), out_tx.clone());
            let closes = key.clone();
            tasks.after_the_last(&key, id, out_tx, async move {
                match request.op.as_str() {
                    "agent.open" => agent_open(request.args, open, spawner, sender).await,
                    _ => close(&open, &closes),
                }
            });
        }
        "agent.addon" => {
            tasks.after_the_last("agent.addon", id, out_tx, agent::addon_op(request.args));
        }
        name if name.starts_with("push.") => {
            let phone = phone.map(str::to_owned);
            tasks.after_the_last(PUSH, id, out_tx, async move {
                push::op(&request.op, &request.args, phone.as_deref()).await
            });
        }
        "file.put" => {
            let answer = match files::put(&request.args, &mut tasks.uploads) {
                Ok(answer) => answer,
                Err(error) => return Later::Answered(Err(error)),
            };
            // Only a whole file that is meant for a pane may have to go further.
            if answer.get("path").is_none() || request.args.get("tab").is_none() {
                return Later::Answered(Ok(answer));
            }
            let (spawner, out_tx) = (spawner.clone(), out_tx.clone());
            tokio::spawn(async move {
                let result = files::pass_on(answer, &request.args, &spawner).await;
                let _ = out_tx.send(response_line(&id, result)).await;
            });
        }
        _ => return Later::No(request),
    }
    Later::Started
}

/// `chat.earlier`, for a conversation that is open.
async fn chat_earlier(source: chat::Source, args: &Value) -> OpResult {
    let before = args
        .get("before")
        .and_then(Value::as_u64)
        .ok_or_else(|| OpError::bad_request("before: the place an answer gave as earlier"))?;
    chat::earlier(source, before).await
}

async fn serve_connection(
    stream: tokio::net::UnixStream,
    spawner: BridgeSpawner,
) -> Result<(), String> {
    // The peer check comes first: nothing a client sends is read before the
    // kernel has confirmed it runs as the same user.
    super::ensure_same_user_peer(&stream).map_err(|error| format!("{error:?}"))?;
    serve_stream(stream, spawner, None).await
}

/// A paired phone's connection, handed over by the phone server in this process: served
/// like a client of the socket, with the phone's key, under which what it registers for
/// notifications is kept (removing the phone removes that too).
pub(super) async fn serve_phone(
    stream: tokio::net::UnixStream,
    spawner: BridgeSpawner,
    phone: String,
) {
    if let Err(error) = serve_stream(stream, spawner, Some(phone)).await {
        log::debug!("phone connection ended: {error}");
    }
}

async fn serve_stream(
    stream: tokio::net::UnixStream,
    spawner: BridgeSpawner,
    phone: Option<String>,
) -> Result<(), String> {
    let (read_half, mut write_half) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_LINES);
    let writer = tokio::spawn(async move {
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                break;
            }
        }
    });

    let mut tasks = ConnectionTasks::default();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_REQUEST_BYTES as u64 + 1)
            .read_line(&mut line)
            .await
            .map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        if read > MAX_REQUEST_BYTES {
            let _ = out_tx
                .send(response_line(
                    &Value::Null,
                    Err(OpError::bad_request("request is too long")),
                ))
                .await;
            break;
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(text) {
            Ok(request) => request,
            Err(err) => {
                let reply = response_line(
                    &Value::Null,
                    Err(OpError::bad_request(format!("not a request: {err}"))),
                );
                if out_tx.send(reply).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let id = request.id.clone();
        let result = match later(request, &spawner, &out_tx, &mut tasks, phone.as_deref()) {
            Later::Started => continue,
            Later::Answered(result) => result,
            Later::No(request) => handle_request(request, &spawner, &out_tx, &mut tasks).await,
        };
        if out_tx.send(response_line(&id, result)).await.is_err() {
            break;
        }
    }

    // A viewer that left without saying so must not leave panes at its size.
    for (_, pane) in tasks.resized.drain() {
        let _ = spawner
            .spawn(move |_, ctx| ops::pane_resize(&pane, None, ctx))
            .await;
    }
    drop(tasks);
    drop(out_tx);
    let _ = writer.await;
    Ok(())
}

/// The requests that are answered in line, each before the next one is read: what a person
/// types has to arrive in the order it was typed. None of them waits for another machine or
/// for the relay (see [`later`] for those).
async fn handle_request(
    request: Request,
    spawner: &BridgeSpawner,
    out_tx: &mpsc::Sender<String>,
    tasks: &mut ConnectionTasks,
) -> OpResult {
    match request.op.as_str() {
        "pane.subscribe" => {
            let pane = ops::PaneRef::from_args(&request.args)?;
            let key = pane.key();
            let before = opened(&tasks.open).subscriptions.remove(&key);
            if let Some(task) = before {
                task.abort();
            }
            let (snapshot, task) =
                mirror::subscribe(pane, key.clone(), spawner.clone(), out_tx.clone()).await?;
            opened(&tasks.open).subscriptions.insert(key, task);
            Ok(snapshot)
        }
        "pane.unsubscribe" => {
            let key = ops::PaneRef::from_args(&request.args)?.key();
            let before = opened(&tasks.open).subscriptions.remove(&key);
            let was_subscribed = match before {
                Some(task) => {
                    task.abort();
                    true
                }
                None => false,
            };
            Ok(json!({ "was_subscribed": was_subscribed }))
        }
        "pane.resize" => {
            let pane = ops::PaneRef::from_args(&request.args)?;
            let size = ops::requested_size(&request.args)?;
            let target = pane.clone();
            let result = spawner
                .spawn(move |_, ctx| ops::pane_resize(&target, Some(size), ctx))
                .await
                .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))??;
            tasks.resized.insert(pane.key(), pane);
            Ok(result)
        }
        "pane.restore" => {
            let pane = ops::PaneRef::from_args(&request.args)?;
            tasks.resized.remove(&pane.key());
            spawner
                .spawn(move |_, ctx| ops::pane_resize(&pane, None, ctx))
                .await
                .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?
        }
        "client.note" => agent::note(&request.args),
        "agent.many" => agent::many::start(&request.args, spawner.clone()),
        "agent.many.state" => agent::many::state(&request.args),
        "agent.many.stop" => agent::many::stop(&request.args),
        // Leaves the session of tmux, screen or the like that the pane shows. It goes on.
        "pane.detach" => {
            let pane = ops::PaneRef::from_args(&request.args)?;
            let seen = chat::seen(&pane, spawner).await?;
            let cannot = || {
                OpError::new(
                    "unsupported",
                    "what runs in this pane cannot be left from here",
                )
            };
            let shell = seen.shell.ok_or_else(cannot)?;
            let on_screen = seen.on_screen();
            if seen.reads_kitty_keys {
                let on_screen = on_screen.clone();
                let first = tokio::task::spawn_blocking(move || {
                    keeper::Look::here()?.before_leaving(shell, &on_screen)
                });
                if let Some(first) = first.await.ok().flatten() {
                    let written = spawner
                        .spawn(move |_, ctx| ops::write(&pane, first.as_bytes().to_vec(), ctx))
                        .await;
                    written.map_err(|_| cannot())??;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
            let left = tokio::task::spawn_blocking(move || {
                let client = keeper::Look::here()?.leave(shell, &on_screen)?;
                // An answer of the tool alone does not say that it has happened.
                (0..15).find_map(|_| {
                    std::thread::sleep(Duration::from_millis(100));
                    (!keeper::Look::here()?.runs(client)).then_some(())
                })
            });
            left.await.ok().flatten().ok_or_else(cannot)?;
            Ok(json!({}))
        }
        // Answered at once; what is found follows as an event, since other
        // machines may have to be asked and the client goes on meanwhile.
        "sessions" => {
            // A look that still runs is left to finish, and looks once more
            // afterwards: a look that is cut short by every new question
            // never answers when one machine is slow, and the part of it that
            // asks other machines cannot be cut short at all.
            if tasks
                .sessions
                .as_ref()
                .is_some_and(|task| !task.is_finished())
            {
                tasks.sessions_again.store(true, Ordering::Relaxed);
                return Ok(json!({}));
            }
            tasks.sessions_again.store(false, Ordering::Relaxed);
            let (spawner, out_tx) = (spawner.clone(), out_tx.clone());
            let again = tasks.sessions_again.clone();
            tasks.sessions = Some(tokio::spawn(async move {
                loop {
                    let asked = spawner
                        .spawn(|_, ctx| (shown::panes(ctx), shown::named_tabs(ctx)))
                        .await;
                    let Ok((panes, named)) = asked else {
                        return;
                    };
                    let looked =
                        tokio::task::spawn_blocking(move || shown::places(panes, named)).await;
                    // When it could not be told what runs, what the client knows stands.
                    let Ok(Some(found)) = looked else {
                        return;
                    };
                    if out_tx
                        .send(format!(r#"{{"event":"sessions","data":{found}}}"#))
                        .await
                        .is_err()
                        || !again.swap(false, Ordering::Relaxed)
                    {
                        return;
                    }
                }
            }));
            Ok(json!({}))
        }
        "watch" => {
            if let Some(task) = tasks.watch.take() {
                task.abort();
            }
            tasks.watch = Some(tokio::spawn(watch_state(spawner.clone(), out_tx.clone())));
            Ok(json!({ "interval_ms": WATCH_INTERVAL.as_millis() as u64 }))
        }
        "unwatch" => {
            if let Some(task) = tasks.watch.take() {
                task.abort();
            }
            Ok(json!({}))
        }
        _ => spawner
            .spawn(move |bridge, ctx| ops::handle(bridge, &request, ctx))
            .await
            .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?,
    }
}

/// Sends the whole state whenever it differs from what was sent last.
///
/// The workspace has no change event for its tab list, so this compares on a
/// timer. Building the state is cheap next to rendering a frame, and it only
/// runs while a client is watching.
async fn watch_state(spawner: BridgeSpawner, out_tx: mpsc::Sender<String>) {
    let mut last: Option<String> = None;
    let mut interval = tokio::time::interval(WATCH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let Ok(state) = spawner.spawn(|_, ctx| state::app_state(ctx)).await else {
            return;
        };
        let text = state.to_string();
        if last.as_deref() == Some(text.as_str()) {
            continue;
        }
        let line = format!(r#"{{"event":"state","data":{text}}}"#);
        last = Some(text);
        if out_tx.send(line).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    async fn answered(out_rx: &mut mpsc::Receiver<String>) -> (Value, Value) {
        let line = out_rx.recv().await.expect("an answer");
        let answer: Value = serde_json::from_str(&line).expect("a line of JSON");
        (answer["id"].clone(), answer["data"].clone())
    }

    /// One slow request does not keep the others waiting, and requests about the same
    /// thing are still answered in the order they came.
    #[tokio::test]
    async fn a_slow_request_holds_up_only_what_is_about_the_same_thing() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        let (let_go, held) = oneshot::channel::<()>();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        tasks.after_the_last("chat:FERN", json!(2), &out_tx, async {
            Ok(json!("closed"))
        });
        tasks.after_the_last("chat:PINE", json!(3), &out_tx, async { Ok(json!("other")) });
        // The one about another conversation is answered while the first still waits.
        assert_eq!(answered(&mut out_rx).await, (json!(3), json!("other")));
        let _ = let_go.send(());
        assert_eq!(answered(&mut out_rx).await, (json!(1), json!("opened")));
        assert_eq!(answered(&mut out_rx).await, (json!(2), json!("closed")));
        // An error is an answer like any other, under the id of its request.
        tasks.after_the_last("chat:FERN", json!(4), &out_tx, async {
            Err(OpError::not_found("no such conversation"))
        });
        let line = out_rx.recv().await.expect("an answer");
        let answer: Value = serde_json::from_str(&line).expect("a line of JSON");
        assert_eq!(answer["id"], 4);
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error"]["code"], "not_found");
    }

    /// What a client follows ends with the client, also what finishes opening only after it
    /// has gone.
    #[tokio::test]
    async fn a_client_that_goes_takes_along_what_it_followed() {
        let tasks = ConnectionTasks::default();
        let open = tasks.open.clone();
        let (alive, ended) = oneshot::channel::<()>();
        let follows = tokio::spawn(async move {
            let _alive = alive;
            std::future::pending::<()>().await;
        });
        opened(&open)
            .subscriptions
            .insert("chat:FERN".to_owned(), follows);
        let idle = tokio::spawn(std::future::pending::<()>());
        opened(&open)
            .subscriptions
            .insert("agent:PINE".to_owned(), idle);
        assert_eq!(
            close(&open, "chat:MAPLE").expect("answered"),
            json!({ "was_open": false })
        );
        assert_eq!(
            close(&open, "agent:PINE").expect("answered"),
            json!({ "was_open": true })
        );
        assert!(!opened(&open).gone);
        drop(tasks);
        assert!(opened(&open).gone);
        assert!(opened(&open).subscriptions.is_empty());
        // The task that followed was ended: what it held is let go.
        assert!(ended.await.is_err());
    }

    /// Requests that wait for their turn are not begun once the client has gone. What a
    /// phone registers for notifications is the exception: it is put down all the same.
    #[tokio::test]
    async fn what_waits_for_its_turn_ends_with_the_client() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        let (let_go, held) = oneshot::channel::<()>();
        let (let_register, registering) = oneshot::channel::<()>();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        tasks.after_the_last(PUSH, json!(2), &out_tx, async move {
            let _ = registering.await;
            Ok(json!("registered"))
        });
        drop(tasks);
        let _ = let_go.send(());
        let _ = let_register.send(());
        assert_eq!(answered(&mut out_rx).await, (json!(2), json!("registered")));
        drop(out_tx);
        assert_eq!(out_rx.recv().await, None);
    }
}
