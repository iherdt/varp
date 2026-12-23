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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// Everything one client has running besides plain requests.
#[derive(Default)]
struct ConnectionTasks {
    subscriptions: HashMap<String, tokio::task::JoinHandle<()>>,
    watch: Option<tokio::task::JoinHandle<()>>,
    /// Panes this client asked to use its own size. They get their size back
    /// when the client says so or goes away.
    resized: HashMap<String, ops::PaneRef>,
    /// Where the files of the conversations are that this client has open.
    chats: HashMap<String, chat::Source>,
    /// Files this client has begun to send.
    uploads: HashMap<String, files::Upload>,
    /// The look for the sessions the panes show, while it runs.
    sessions: Option<tokio::task::JoinHandle<()>>,
    /// Asked again while that look ran: it looks once more when it is done.
    sessions_again: Arc<AtomicBool>,
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        for (_, task) in self.subscriptions.drain() {
            task.abort();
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
        if request.op == "agent.do" {
            // Takes as long as the agent's screen does, and the client goes on
            // meanwhile. It is finished also when the client goes away: not
            // left in the middle of a menu.
            let (spawner, out_tx) = (spawner.clone(), out_tx.clone());
            tokio::spawn(async move {
                let result = agent::do_op(&request.args, spawner).await;
                let _ = out_tx.send(response_line(&id, result)).await;
            });
            continue;
        }
        if matches!(
            request.op.as_str(),
            "chat.picture" | "chat.file" | "chat.step"
        ) {
            // Read meanwhile: the conversation it stands in goes on.
            let source = chat::Target::from_args(&request.args)
                .map(|target| tasks.chats.get(&target.key()).cloned());
            let out_tx = out_tx.clone();
            tokio::spawn(async move {
                let result = match source {
                    Ok(Some(source)) if request.op == "chat.file" => {
                        previews::file(source, request.args).await
                    }
                    Ok(Some(source)) if request.op == "chat.step" => {
                        steps::step(source, request.args).await
                    }
                    Ok(Some(source)) => pictures::picture(source, request.args).await,
                    Ok(None) => Err(OpError::not_found(
                        "that conversation is not open: chat.open comes first",
                    )),
                    Err(err) => Err(err),
                };
                let _ = out_tx.send(response_line(&id, result)).await;
            });
            continue;
        }
        let result = handle_request(request, &spawner, &out_tx, &mut tasks, phone.as_deref()).await;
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

async fn handle_request(
    request: Request,
    spawner: &BridgeSpawner,
    out_tx: &mpsc::Sender<String>,
    tasks: &mut ConnectionTasks,
    phone: Option<&str>,
) -> OpResult {
    match request.op.as_str() {
        "pane.subscribe" => {
            let pane = ops::PaneRef::from_args(&request.args)?;
            let key = pane.key();
            if let Some(task) = tasks.subscriptions.remove(&key) {
                task.abort();
            }
            let (snapshot, task) =
                mirror::subscribe(pane, key.clone(), spawner.clone(), out_tx.clone()).await?;
            tasks.subscriptions.insert(key, task);
            Ok(snapshot)
        }
        "pane.unsubscribe" => {
            let key = ops::PaneRef::from_args(&request.args)?.key();
            let was_subscribed = match tasks.subscriptions.remove(&key) {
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
        "chat.open" => {
            let target = chat::Target::from_args(&request.args)?;
            let key = target.key();
            if let Some(task) = tasks.subscriptions.remove(&key) {
                task.abort();
            }
            tasks.chats.remove(&key);
            let (answer, task, source) =
                chat::open(target, key.clone(), spawner.clone(), out_tx.clone()).await?;
            tasks.subscriptions.insert(key.clone(), task);
            tasks.chats.insert(key, source);
            Ok(answer)
        }
        "agent.open" => {
            let (pane, key) = agent::key(&request.args)?;
            if let Some(task) = tasks.subscriptions.remove(&key) {
                task.abort();
            }
            let (answer, task) =
                agent::open(pane, key.clone(), spawner.clone(), out_tx.clone()).await?;
            tasks.subscriptions.insert(key, task);
            Ok(answer)
        }
        "agent.close" => {
            let (_, key) = agent::key(&request.args)?;
            let was_open = match tasks.subscriptions.remove(&key) {
                Some(task) => {
                    task.abort();
                    true
                }
                None => false,
            };
            chat::closed(was_open)
        }
        "agent.addon" => agent::addon_op(request.args).await,
        "client.note" => agent::note(&request.args),
        "agent.many" => agent::many::start(&request.args, spawner.clone()),
        "agent.many.state" => agent::many::state(&request.args),
        "agent.many.stop" => agent::many::stop(&request.args),
        op if op.starts_with("push.") => push::op(op, &request.args, phone).await,
        "chat.earlier" => {
            let key = chat::Target::from_args(&request.args)?.key();
            let before = request
                .args
                .get("before")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    OpError::bad_request("before: the place an answer gave as earlier")
                })?;
            let source = tasks.chats.get(&key).cloned().ok_or_else(|| {
                OpError::not_found("that conversation is not open: chat.open comes first")
            })?;
            chat::earlier(source, before).await
        }
        "chat.close" => {
            let key = chat::Target::from_args(&request.args)?.key();
            tasks.chats.remove(&key);
            let was_open = match tasks.subscriptions.remove(&key) {
                Some(task) => {
                    task.abort();
                    true
                }
                None => false,
            };
            chat::closed(was_open)
        }
        "file.put" => {
            let answer = files::put(&request.args, &mut tasks.uploads)?;
            files::pass_on(answer, &request.args, &spawner).await
        }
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
