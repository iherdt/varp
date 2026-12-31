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
pub(crate) mod desk;
mod far;
mod favorites;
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
#[cfg(target_os = "macos")]
pub(crate) mod sparkle;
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
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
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

/// For how many of these looks in a row a new list of tabs lets a client's other lines go first
/// ([`watch_state`]).
const OTHERS_FIRST: u32 = 3;

/// How the event with the list of tabs begins ([`state_event`]).
const STATE_EVENT: &str = r#"{"event":"state","data":"#;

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
#[derive(Debug, Clone)]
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

/// What the app asks of `agent.do` for the menu of a tab ([`RemoteBridgeServer::lead`]): the
/// request a client sends.
fn lead_request(tab: &str, pane: &str, leads: bool) -> Value {
    let what = match leads {
        true => "lead",
        false => "unlead",
    };
    json!({ "tab": tab, "pane": pane, "do": what })
}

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
        // Before the first window is made, so that no tab and no window has an id of an earlier
        // run.
        let first = state::first_id(std::time::SystemTime::now());
        warpui::EntityId::begin_at(first);
        warpui::WindowId::begin_at(first);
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

    /// What `agent.do` with `lead` (`leads`) or `unlead` does for the session in a pane, asked
    /// for in the app itself: the menu of a tab. The words are typed and the mark is kept as
    /// for a client, with the same refusals. The answer says why it was not done, in the
    /// computer's own short words ("the agent is not at its prompt"). `None` while the bridge
    /// does not run.
    pub(crate) fn lead(
        &self,
        tab: String,
        pane: String,
        leads: bool,
        ctx: &mut ModelContext<Self>,
    ) -> Option<tokio::task::JoinHandle<Result<(), String>>> {
        let runtime = self.runtime.as_ref()?;
        let spawner = LocalControlBridge::handle(ctx).update(ctx, |_, ctx| ctx.spawner());
        let args = lead_request(&tab, &pane, leads);
        Some(runtime.spawn(async move {
            let told = agent::do_op(&args, spawner).await;
            told.map(|_| ()).map_err(|error| error.message)
        }))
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
        // Varp: the computer kept awake, and the item in the menu bar (see `desk`).
        desk::start(runtime.handle(), spawner.clone());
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

impl Open {
    /// A conversation or an agent is opened again: what followed it so far ends. Where the
    /// files of a conversation are stays known until the new place is put down: what is read
    /// of it while it opens (a picture, a step, an earlier part) is read from there.
    fn opens_again(&mut self, key: &str) {
        if let Some(task) = self.subscriptions.remove(key) {
            task.abort();
        }
    }

    /// Puts down what was opened. For a client that has gone meanwhile it ends at once.
    fn follows(
        &mut self,
        key: String,
        task: tokio::task::JoinHandle<()>,
        chat: Option<chat::Source>,
    ) {
        if self.gone {
            task.abort();
            return;
        }
        if let Some(before) = self.subscriptions.insert(key.clone(), task) {
            before.abort();
        }
        if let Some(chat) = chat {
            self.chats.insert(key, chat);
        }
    }
}

type Opened = Arc<Mutex<Open>>;

fn opened(open: &Opened) -> MutexGuard<'_, Open> {
    open.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The key under which the `push.` requests of a client wait for each other.
const PUSH: &str = "push";

/// How many requests of one client may be under way at a time besides the ones answered in
/// line ([`later`]). With all of them under way the next such request waits, and with it
/// everything the client sends after it: a client that asks without end, or does not take its
/// answers, is not read from meanwhile. A tab that shows another machine takes four places when
/// it is opened and left, each for as long as that machine is waited for: with few places two
/// such tabs would hold up what is typed into any other.
const UNDER_WAY_MOST: u32 = 32;

/// How many requests of one client are read and wait for the one before them to be answered.
const READ_AHEAD: usize = 32;

/// The place of one request that is under way, given back when it is answered.
type Slot = Option<OwnedSemaphorePermit>;

/// Which client asked last for the size of a pane, by pane. One that ends gives a pane its own
/// size back only while nobody else has asked since: a phone that lost its connection is back on
/// a new one long before the old one is known to have ended.
static SIZED_BY: std::sync::Mutex<std::collections::BTreeMap<String, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn sized_by() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, u64>> {
    SIZED_BY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether the size of this pane is still the one this client asked for. It is nobody's then.
fn gives_back(pane: &str, client: u64) -> bool {
    let mut sized = sized_by();
    let own = sized.get(pane) == Some(&client);
    if own {
        sized.remove(pane);
    }
    own
}

/// Everything one client has running besides plain requests.
struct ConnectionTasks {
    /// This client among all since the app started ([`SIZED_BY`]).
    number: u64,
    open: Opened,
    /// The last of the requests that are answered one after the other while the client goes
    /// on, by what they are about: the key of a subscription, or [`PUSH`].
    pending: HashMap<String, tokio::task::JoinHandle<()>>,
    /// What was started for this client and is of no use without it, to end it with the client.
    started: Vec<tokio::task::AbortHandle>,
    /// The places for requests that are under way ([`UNDER_WAY_MOST`]).
    under_way: Arc<Semaphore>,
    watch: Option<tokio::task::JoinHandle<()>>,
    /// A list of tabs that the watch sent is on its way: it waits in the queue or is being
    /// written ([`write_lines`]).
    list_waits: Arc<AtomicBool>,
    /// The state as this client was told it last while nothing watched: a `watch` begins from it.
    state_told: Option<String>,
    /// Panes this client asked to use its own size. They get their size back
    /// when the client says so or goes away.
    resized: HashMap<String, ops::PaneRef>,
    /// Files this client has begun to send.
    uploads: HashMap<String, files::Upload>,
    /// The look for the sessions the panes show, while it runs.
    sessions: Option<tokio::task::JoinHandle<()>>,
    /// Asked again while that look ran: it looks once more when it is done.
    sessions_again: Arc<AtomicBool>,
    /// Tells the client the favorites whenever they change ([`favorites::tell`]).
    favorites: Option<tokio::task::JoinHandle<()>>,
}

impl Default for ConnectionTasks {
    fn default() -> Self {
        static CLIENTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            number: CLIENTS.fetch_add(1, Ordering::Relaxed),
            open: Opened::default(),
            pending: HashMap::new(),
            started: Vec::new(),
            under_way: Arc::new(Semaphore::new(UNDER_WAY_MOST as usize)),
            watch: None,
            list_waits: Arc::default(),
            state_told: None,
            resized: HashMap::new(),
            uploads: HashMap::new(),
            sessions: None,
            sessions_again: Arc::default(),
            favorites: None,
        }
    }
}

/// What comes of `work`, also when it panics: then the error `internal`. A request is always
/// answered; the client that sent it waits for nothing else.
async fn whole<W>(work: W) -> OpResult
where
    W: std::future::Future<Output = OpResult>,
{
    use futures::FutureExt as _;

    match std::panic::AssertUnwindSafe(work).catch_unwind().await {
        Ok(result) => result,
        Err(_) => {
            log::error!("a request of a client ended in a panic");
            Err(OpError::new(
                "internal",
                "something went wrong in Varp while this was done",
            ))
        }
    }
}

impl ConnectionTasks {
    /// Starts `work` and answers the request `id` with what comes of it, while the client goes
    /// on. `stays`: it is finished also when the client goes away meanwhile.
    fn start<W>(
        &mut self,
        id: Value,
        out_tx: &mpsc::Sender<String>,
        slot: Slot,
        stays: bool,
        work: W,
    ) where
        W: std::future::Future<Output = OpResult> + Send + 'static,
    {
        let out_tx = out_tx.clone();
        let task = tokio::spawn(async move {
            let _slot = slot;
            let result = whole(work).await;
            let _ = out_tx.send(response_line(&id, result)).await;
        });
        if !stays {
            self.ends_with_the_client(&task);
        }
    }

    /// As [`Self::start`], for requests about one thing (a conversation that is opened, then
    /// closed): what was started before under the same `key` is finished first, so they keep
    /// their order, and nothing else waits for them. Work whose turn comes after the client
    /// has gone is not begun (but for what a phone registers for notifications, [`PUSH`]).
    fn after_the_last<W>(
        &mut self,
        key: &str,
        id: Value,
        out_tx: &mpsc::Sender<String>,
        slot: Slot,
        work: W,
    ) where
        W: std::future::Future<Output = OpResult> + Send + 'static,
    {
        self.pending.retain(|_, task| !task.is_finished());
        let before = self.pending.remove(key);
        let out_tx = out_tx.clone();
        let open = self.open.clone();
        let stays = key == PUSH;
        let task = tokio::spawn(async move {
            let _slot = slot;
            if let Some(before) = before {
                let _ = before.await;
            }
            let gone = opened(&open).gone;
            if gone && !stays {
                return;
            }
            let result = whole(work).await;
            let _ = out_tx.send(response_line(&id, result)).await;
        });
        if !stays {
            self.ends_with_the_client(&task);
        }
        self.pending.insert(key.to_owned(), task);
    }

    fn ends_with_the_client(&mut self, task: &tokio::task::JoinHandle<()>) {
        self.started.retain(|task| !task.is_finished());
        self.started.push(task.abort_handle());
    }

    /// Notes the answer to `state`, so that a `watch` that follows does not send the same once
    /// more. Not while a watch runs: its events take the client further, and a later watch that
    /// finds the tabs as they were in this answer would then say nothing.
    fn tells_state(&mut self, state: &Value) {
        if self.watch.is_none() {
            self.state_told = Some(state.to_string());
        }
    }
}

/// Waits until everything that was started for a client and is answered later is done, or
/// until nothing can be written to the client any more: `true` then. A client may send a
/// request and close its side at once (`nc -U`), and still reads the answer.
async fn all_answered(under_way: &Semaphore, writer: &mut tokio::task::JoinHandle<()>) -> bool {
    tokio::select! {
        _ = under_way.acquire_many(UNDER_WAY_MOST) => false,
        _ = writer => true,
    }
}

impl Drop for ConnectionTasks {
    fn drop(&mut self) {
        // First, so that what waits for its turn does not begin.
        opened(&self.open).gone = true;
        // Nothing of this is of use without the client: also not the requests in the middle of
        // a row, which nothing else holds. What a phone registered for notifications is put
        // down all the same, and is not among these.
        for task in self.started.drain(..) {
            task.abort();
        }
        self.pending.clear();
        {
            let mut open = opened(&self.open);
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
        if let Some(task) = self.favorites.take() {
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
    opened(&open).opens_again(&key);
    let (answer, task, source) = chat::open(target, key.clone(), spawner, out_tx).await?;
    opened(&open).follows(key, task, Some(source));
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
    opened(&open).opens_again(&key);
    let (answer, task) = agent::open(pane, key.clone(), spawner, out_tx).await?;
    opened(&open).follows(key, task, None);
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

/// Whether a request of this name may be started and answered later ([`later`]). Such a one
/// takes a place among the requests under way ([`UNDER_WAY_MOST`]) before it is looked at.
fn starts_later(op: &str) -> bool {
    matches!(
        op,
        "agent.do"
            | "agent.open"
            | "agent.close"
            | "agent.addon"
            | "agent.threads"
            | "agent.thread"
            | "agent.plan"
            | "chat.open"
            | "chat.close"
            | "chat.picture"
            | "chat.file"
            | "chat.step"
            | "chat.earlier"
            | "file.put"
    ) || (op.starts_with("push.") && op != SEEN)
        || op == ROUTE
        || op == ROUTE_SET
}

/// A paired phone says its id on the way by key and hears this Mac's ticket
/// (`phone/route.rs`).
const ROUTE: &str = "route.register";

/// A paired phone turns "Connect from anywhere" on or off for this Mac, as the button in
/// Settings does (`phone::route_set`).
const ROUTE_SET: &str = "route.set";

/// `push.seen` says which pane a phone shows right now. It waits for nothing, and it is
/// answered in line: behind a slower `push.` request the time it counts from would begin late.
const SEEN: &str = "push.seen";

/// Starts what may take a while and lets the client go on meanwhile: a conversation or an
/// agent that is looked for (another machine may have to answer), a part of a conversation
/// that is read, a file that is passed on to another machine, what the relay is asked. Each
/// answer carries the id of its request, so a client tells them apart in whatever order they
/// come. One slow request must not keep a phone's whole connection waiting.
///
/// What a person types stays in line and so in order (`pane.write`, `pane.run`, keys, and
/// `pane.detach`, which presses keys too), and so do the pieces of a file: only the last
/// step of `file.put`, passing the stored file on, is waited for here.
///
/// `slot` is the place the request has among those under way: it goes along with what is
/// started, and is free again at once when the request is answered in line after all.
fn later(
    request: Request,
    spawner: &BridgeSpawner,
    out_tx: &mpsc::Sender<String>,
    tasks: &mut ConnectionTasks,
    phone: Option<&str>,
    slot: Slot,
) -> Later {
    let id = request.id.clone();
    // Its own copy of the name: the request itself goes along with what is started.
    let op = request.op.clone();
    match op.as_str() {
        "agent.do" => {
            // Takes as long as the agent's screen does, and the client goes on
            // meanwhile. It is finished also when the client goes away: not
            // left in the middle of a menu.
            let spawner = spawner.clone();
            tasks.start(id, out_tx, slot, true, async move {
                agent::do_op(&request.args, spawner).await
            });
        }
        "agent.threads" | "agent.thread" | "agent.plan" => {
            // The pane is looked at and files are read: the client goes on meanwhile. Of no
            // use without the client.
            let spawner = spawner.clone();
            tasks.start(id, out_tx, slot, false, async move {
                agent::read_op(&request.op, &request.args, spawner).await
            });
        }
        "chat.picture" | "chat.file" | "chat.step" | "chat.earlier" => {
            // Read meanwhile: the conversation it stands in goes on.
            let source = chat::Target::from_args(&request.args)
                .map(|target| opened(&tasks.open).chats.get(&target.key()).cloned());
            tasks.start(id, out_tx, slot, false, async move {
                match source {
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
                }
            });
        }
        "chat.open" | "chat.close" => {
            let key = match chat::Target::from_args(&request.args) {
                Ok(target) => target.key(),
                Err(error) => return Later::Answered(Err(error)),
            };
            let (open, spawner, sender) = (tasks.open.clone(), spawner.clone(), out_tx.clone());
            let closes = key.clone();
            tasks.after_the_last(&key, id, out_tx, slot, async move {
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
            tasks.after_the_last(&key, id, out_tx, slot, async move {
                match request.op.as_str() {
                    "agent.open" => agent_open(request.args, open, spawner, sender).await,
                    _ => close(&open, &closes),
                }
            });
        }
        "agent.addon" => {
            let work = agent::addon_op(request.args);
            tasks.after_the_last("agent.addon", id, out_tx, slot, work);
        }
        name if name.starts_with("push.") && name != SEEN => {
            let phone = phone.map(str::to_owned);
            tasks.after_the_last(PUSH, id, out_tx, slot, async move {
                push::op(&request.op, &request.args, phone.as_deref()).await
            });
        }
        ROUTE => {
            let phone = phone.map(str::to_owned);
            tasks.after_the_last(ROUTE, id, out_tx, slot, async move {
                let args = request.args;
                tokio::task::spawn_blocking(move || phone::route_register(&args, phone.as_deref()))
                    .await
                    .unwrap_or(Err("the list could not be written"))
                    .map_err(OpError::bad_request)
            });
        }
        ROUTE_SET => {
            let phone = phone.map(str::to_owned);
            tasks.after_the_last(ROUTE, id, out_tx, slot, async move {
                let args = request.args;
                tokio::task::spawn_blocking(move || phone::route_set(&args, phone.as_deref()))
                    .await
                    .unwrap_or_else(|_| Err("it could not be changed".to_owned()))
                    .map_err(OpError::bad_request)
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
            let spawner = spawner.clone();
            tasks.start(id, out_tx, slot, true, async move {
                files::pass_on(answer, &request.args, &spawner).await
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
    let (read_half, write_half) = stream.into_split();
    let (out_tx, out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_LINES);
    let mut tasks = ConnectionTasks::default();
    let writer = tokio::spawn(write_lines(write_half, out_rx, tasks.list_waits.clone()));
    // Every client hears of a change of the favorites, whoever made it.
    let stars = crate::workspace::favorites::store().follow();
    tasks.favorites = Some(tokio::spawn(favorites::tell(stars, out_tx.clone())));

    let (asked_tx, mut asked) = mpsc::channel::<Request>(READ_AHEAD);
    let reader = tokio::spawn(read_requests(read_half, out_tx.clone(), asked_tx));
    while let Some(request) = asked.recv().await {
        let id = request.id.clone();
        // A place among the requests under way, for one that is answered later. With all
        // places taken this waits, and nothing more is read from the client meanwhile.
        let slot = if starts_later(&request.op) {
            let under_way = tasks.under_way.clone();
            under_way.acquire_owned().await.ok()
        } else {
            None
        };
        let phone = phone.as_deref();
        let result = match later(request, &spawner, &out_tx, &mut tasks, phone, slot) {
            Later::Started => continue,
            Later::Answered(result) => result,
            Later::No(request) => {
                handle_request(request, &spawner, &out_tx, &mut tasks, phone).await
            }
        };
        if out_tx.send(response_line(&id, result)).await.is_err() {
            break;
        }
    }
    // Ended already when the client is done. Else nothing can be written to it any more, and
    // nothing more is read from it.
    reader.abort();
    let read = reader.await.unwrap_or(Ok(()));

    // The client has said all it had to say, or is gone. What it asked for and is still under
    // way is answered all the same, for as long as something can be written to it: a client
    // may send a request and close its side at once.
    let mut writer = writer;
    let under_way = tasks.under_way.clone();
    let writer_ended = all_answered(&under_way, &mut writer).await;

    // A viewer that left without saying so must not leave panes at its size.
    let number = tasks.number;
    for (key, pane) in tasks.resized.drain() {
        if !gives_back(&key, number) {
            continue;
        }
        let _ = spawner
            .spawn(move |_, ctx| ops::pane_resize(&pane, None, ctx))
            .await;
    }
    drop(tasks);
    drop(out_tx);
    if !writer_ended {
        let _ = writer.await;
    }
    read
}

/// Writes a client's lines in the order they were queued, and says when a list of tabs has gone
/// out (`list_waits`). Ends when nothing can be written to the client any more.
async fn write_lines<W>(mut to: W, mut lines: mpsc::Receiver<String>, list_waits: Arc<AtomicBool>)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    while let Some(mut line) = lines.recv().await {
        let is_list = line.starts_with(STATE_EVENT);
        line.push('\n');
        if to.write_all(line.as_bytes()).await.is_err() {
            return;
        }
        if is_list {
            list_waits.store(false, Ordering::Relaxed);
        }
    }
}

/// Reads what a client asks for, line by line, and hands it on. `hello` is answered right here:
/// not after what is under way, and not on the app's main thread. With it a phone asks whether
/// its line is alive, and a Mac that is busy, or shows a question nobody has answered yet, is.
async fn read_requests(
    read_half: tokio::net::unix::OwnedReadHalf,
    out_tx: mpsc::Sender<String>,
    asked: mpsc::Sender<Request>,
) -> Result<(), String> {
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
            return Ok(());
        }
        if read > MAX_REQUEST_BYTES {
            let _ = out_tx
                .send(response_line(
                    &Value::Null,
                    Err(OpError::bad_request("request is too long")),
                ))
                .await;
            return Ok(());
        }
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        let goes_on = match serde_json::from_str::<Request>(text) {
            Ok(request) if request.op == "hello" => out_tx
                .send(response_line(&request.id, Ok(ops::hello())))
                .await
                .is_ok(),
            Ok(request) => asked.send(request).await.is_ok(),
            Err(err) => {
                let reply = response_line(
                    &Value::Null,
                    Err(OpError::bad_request(format!("not a request: {err}"))),
                );
                out_tx.send(reply).await.is_ok()
            }
        };
        if !goes_on {
            return Ok(());
        }
    }
}

/// The requests that are answered in line, each before the next one is read: what a person
/// types has to arrive in the order it was typed. None of them waits for another machine or
/// for the relay (see [`later`] for those).
async fn handle_request(
    request: Request,
    spawner: &BridgeSpawner,
    out_tx: &mpsc::Sender<String>,
    tasks: &mut ConnectionTasks,
    phone: Option<&str>,
) -> OpResult {
    match request.op.as_str() {
        SEEN => push::op(SEEN, &request.args, phone).await,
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
            sized_by().insert(pane.key(), tasks.number);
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
            sized_by().remove(&pane.key());
            spawner
                .spawn(move |_, ctx| ops::pane_resize(&pane, None, ctx))
                .await
                .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?
        }
        "layout.open" => {
            let closing = |_| OpError::new("app_closing", "Warp is shutting down");
            let args = request.args;
            let (mut answer, new_window) = spawner
                .spawn(move |_, ctx| ops::layout_open(&args, ctx))
                .await
                .map_err(closing)??;
            // A new window is made when the main thread is done with that request. Asked
            // once more, it is there, and its tabs can be told.
            if let Some(before) = new_window {
                let found = spawner
                    .spawn(move |_, ctx| ops::tabs_of_new_window(&before, ctx))
                    .await
                    .ok()
                    .flatten();
                if let Some((window, tabs)) = found {
                    answer["window"] = json!(window);
                    answer["tabs"] = json!(tabs);
                }
            }
            Ok(answer)
        }
        "client.note" => agent::note(&request.args),
        // The stars are the computer's own: a file is written, the app's thread is not asked.
        op if favorites::is_op(op) => favorites::op(op, &request.args).await,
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
        "state" => {
            let state = spawner
                .spawn(|_, ctx| state::app_state(ctx))
                .await
                .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?;
            tasks.tells_state(&state);
            Ok(state)
        }
        "watch" => {
            if let Some(task) = tasks.watch.take() {
                task.abort();
            }
            let told = tasks.state_told.take();
            let spawner = spawner.clone();
            let look = move || {
                let spawner = spawner.clone();
                async move { spawner.spawn(|_, ctx| state::app_state(ctx)).await.ok() }
            };
            let watch = watch_state(look, out_tx.clone(), tasks.list_waits.clone(), told);
            tasks.watch = Some(tokio::spawn(watch));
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

/// Sends the whole state whenever it differs from what the client was told last. `told` is what
/// it has already, as the answer to `state`; without that it is sent the state at once.
///
/// The workspace has no change event for its tab list, so this compares on a
/// timer. Building the state is cheap next to rendering a frame, and it only
/// runs while a client is watching.
///
/// On a slow line only the newest list is of use, and everything else a client is sent stands
/// behind the lists that went before it. So a look is left out while the list before it is still
/// on its way (`list_waits`), and also while other lines wait to go out, but then only
/// [`OTHERS_FIRST`] times in a row: a conversation or the output of a terminal can keep a line
/// busy for as long as it likes. Nothing is lost by it: what the client was told last stays as it
/// is, and the next look that is made sends what is so by then.
async fn watch_state<L, F>(
    mut look: L,
    out_tx: mpsc::Sender<String>,
    list_waits: Arc<AtomicBool>,
    mut told: Option<String>,
) where
    L: FnMut() -> F,
    F: std::future::Future<Output = Option<Value>>,
{
    let mut interval = tokio::time::interval(WATCH_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut left_out = 0;
    loop {
        interval.tick().await;
        // The writer has ended: the list it did not get out waits for ever.
        if out_tx.is_closed() {
            return;
        }
        if list_waits.load(Ordering::Relaxed) {
            // The other lines get their turns after it.
            left_out = 0;
            continue;
        }
        let others_wait = out_tx.capacity() < out_tx.max_capacity();
        if others_wait && told.is_some() && left_out < OTHERS_FIRST {
            left_out += 1;
            continue;
        }
        left_out = 0;
        let Some(state) = look().await else {
            return;
        };
        let Some(line) = state_event(&mut told, &state) else {
            continue;
        };
        // Its place first: a watch that is ended while it waits for one leaves nothing behind that
        // says a list is on its way.
        let Ok(place) = out_tx.reserve().await else {
            return;
        };
        list_waits.store(true, Ordering::Relaxed);
        place.send(line);
    }
}

/// The event with this state, for a client that was told `told` last. `None` when that is it.
fn state_event(told: &mut Option<String>, state: &Value) -> Option<String> {
    let text = state.to_string();
    if told.as_deref() == Some(text.as_str()) {
        return None;
    }
    let line = format!("{STATE_EVENT}{text}}}");
    *told = Some(text);
    Some(line)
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

    /// Whether this comes to an end within a moment.
    async fn soon<T>(wait: impl std::future::Future<Output = T>) -> Option<T> {
        tokio::time::timeout(Duration::from_millis(100), wait)
            .await
            .ok()
    }

    /// `hello` is answered while everything else a client asked for waits: it is how a phone asks
    /// whether its line is alive.
    #[tokio::test]
    async fn a_sign_of_life_does_not_wait_for_what_is_under_way() {
        let (phone, mac) = tokio::net::UnixStream::pair().expect("a pair of sockets");
        let (read_half, _write_half) = mac.into_split();
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        // Nobody takes what is asked for: the app is busy.
        let (asked_tx, mut asked) = mpsc::channel::<Request>(READ_AHEAD);
        let reader = tokio::spawn(read_requests(read_half, out_tx, asked_tx));
        let (_phone_reads, mut phone_writes) = phone.into_split();
        for number in 1..READ_AHEAD {
            let line = format!("{{\"id\":{number},\"op\":\"state\",\"args\":{{}}}}\n");
            phone_writes
                .write_all(line.as_bytes())
                .await
                .expect("it is written");
        }
        phone_writes
            .write_all(b"no request\n{\"id\":\"alive\",\"op\":\"hello\"}\n")
            .await
            .expect("it is written");
        let refused = out_rx.recv().await.expect("an answer");
        assert!(refused.contains("not a request"), "{refused}");
        let (id, data) = answered(&mut out_rx).await;
        assert_eq!(id, json!("alive"));
        assert_eq!(data["protocol"], json!(REMOTE_PROTOCOL_VERSION));
        // The rest waits in its order, and the end of the client ends the reading.
        drop(phone_writes);
        for number in 1..READ_AHEAD {
            assert_eq!(asked.recv().await.expect("a request").id, json!(number));
        }
        assert!(asked.recv().await.is_none());
        assert_eq!(reader.await.expect("it ended"), Ok(()));
    }

    /// A phone asks for the state and then watches: it is not sent the same a second time.
    #[tokio::test]
    async fn a_client_that_has_the_state_is_sent_it_again_when_it_changed() {
        let before = json!({ "windows": ["FERN"] });
        let now = json!({ "windows": ["PINE"] });
        let mut tasks = ConnectionTasks::default();
        tasks.tells_state(&before);
        let mut told = tasks.state_told.take();
        assert_eq!(state_event(&mut told, &before), None);
        let line = state_event(&mut told, &now).expect("it changed");
        let event: Value = serde_json::from_str(&line).expect("a line of JSON");
        assert_eq!(event, json!({ "event": "state", "data": now }));
        assert_eq!(state_event(&mut told, &now), None);
        assert!(state_event(&mut told, &before).is_some());
        // One that never asked is sent it at once.
        assert!(state_event(&mut None, &now).is_some());

        // Asked for while a watch runs (somebody pulls the list down): the events after it take
        // the client further, so it does not count for the next watch.
        tasks.watch = Some(tokio::spawn(std::future::pending::<()>()));
        tasks.tells_state(&before);
        assert_eq!(tasks.state_told, None);
        // Nothing watches any more: the next answer counts again.
        if let Some(watch) = tasks.watch.take() {
            watch.abort();
        }
        tasks.tells_state(&now);
        assert_eq!(tasks.state_told, Some(now.to_string()));
    }

    /// How many lines wait to be written.
    fn waiting(out_tx: &mpsc::Sender<String>) -> usize {
        out_tx.max_capacity() - out_tx.capacity()
    }

    /// On a line that takes nothing one list of tabs waits, and not one for each look. When the
    /// line is free again the client gets the newest one, also when nothing changes any more.
    #[tokio::test(start_paused = true)]
    async fn one_list_waits_for_a_slow_client_and_the_newest_follows() {
        let (out_tx, out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_LINES);
        let list_waits = Arc::new(AtomicBool::new(false));
        let tabs = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let now = tabs.clone();
        let look = move || {
            let now = now.load(Ordering::Relaxed);
            async move { Some(json!({ "windows": [now] })) }
        };
        let watch = tokio::spawn(watch_state(look, out_tx.clone(), list_waits.clone(), None));
        for change in 1..=50 {
            tabs.store(change, Ordering::Relaxed);
            tokio::time::sleep(WATCH_INTERVAL).await;
        }
        assert_eq!(waiting(&out_tx), 1);

        let (mac, phone) = tokio::io::duplex(1024);
        let writer = tokio::spawn(write_lines(mac, out_rx, list_waits));
        let mut heard = BufReader::new(phone).lines();
        let newest = r#"{"event":"state","data":{"windows":[50]}}"#;
        let first = heard.next_line().await.expect("it is read");
        assert!(first.is_some_and(|line| line.starts_with(STATE_EVENT) && line != newest));
        let next = heard.next_line().await.expect("it is read");
        assert_eq!(next.as_deref(), Some(newest));
        // And that was all.
        let more = tokio::time::timeout(WATCH_INTERVAL * 20, heard.next_line()).await;
        assert!(more.is_err(), "{more:?}");
        // The line breaks: the watch ends with it, also when a list was on its way.
        drop(heard);
        tabs.store(51, Ordering::Relaxed);
        tokio::time::sleep(WATCH_INTERVAL * 3).await;
        assert!(writer.is_finished() && watch.is_finished());
    }

    /// Other lines go first. A list follows at the next look when they are gone, and after a few
    /// looks when they never are: on a busy line something waits at every look.
    #[tokio::test(start_paused = true)]
    async fn a_list_of_tabs_lets_other_lines_go_first_for_a_few_looks() {
        let told = || Some(json!({ "windows": ["FERN"] }).to_string());
        let look = || async { Some(json!({ "windows": ["PINE"] })) };
        let (out_tx, mut out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_LINES);
        out_tx.send("output".to_owned()).await.expect("it waits");
        let watch = tokio::spawn(watch_state(look, out_tx.clone(), Arc::default(), told()));
        tokio::time::sleep(WATCH_INTERVAL * 2).await;
        assert_eq!(waiting(&out_tx), 1);
        assert_eq!(out_rx.recv().await.as_deref(), Some("output"));
        let free = tokio::time::Instant::now();
        let list = out_rx.recv().await.expect("a list");
        assert!(list.starts_with(STATE_EVENT), "{list}");
        assert!(free.elapsed() < WATCH_INTERVAL * 2, "{:?}", free.elapsed());
        watch.abort();

        let (out_tx, _out_rx) = mpsc::channel::<String>(OUTBOUND_QUEUE_LINES);
        out_tx.send("output".to_owned()).await.expect("it waits");
        let begun = tokio::time::Instant::now();
        let watch = tokio::spawn(watch_state(look, out_tx.clone(), Arc::default(), told()));
        while waiting(&out_tx) < 2 && begun.elapsed() < WATCH_INTERVAL * 100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let waited = begun.elapsed();
        let looks = |count: u32| WATCH_INTERVAL * count;
        assert!(
            waited >= looks(OTHERS_FIRST) && waited < looks(OTHERS_FIRST + 1),
            "{waited:?}"
        );
        watch.abort();
    }

    /// The size a pane has belongs to the client that asked for it last.
    #[test]
    fn a_client_that_ends_takes_only_its_own_size_along() {
        let (old, new) = (
            ConnectionTasks::default().number,
            ConnectionTasks::default().number,
        );
        assert_ne!(old, new);
        sized_by().insert("pane of FERN".to_owned(), old);
        // The phone is back on a new connection and asks again; then the old one ends.
        sized_by().insert("pane of FERN".to_owned(), new);
        assert!(!gives_back("pane of FERN", old));
        assert!(gives_back("pane of FERN", new));
        assert!(!gives_back("pane of FERN", new));
    }

    /// One slow request does not keep the others waiting, and requests about the same
    /// thing are still answered in the order they came.
    #[tokio::test]
    async fn a_slow_request_holds_up_only_what_is_about_the_same_thing() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        let (let_go, held) = oneshot::channel::<()>();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, None, async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        tasks.after_the_last("chat:FERN", json!(2), &out_tx, None, async {
            Ok(json!("closed"))
        });
        tasks.after_the_last("chat:PINE", json!(3), &out_tx, None, async {
            Ok(json!("other"))
        });
        // The one about another conversation is answered while the first still waits.
        assert_eq!(answered(&mut out_rx).await, (json!(3), json!("other")));
        let _ = let_go.send(());
        assert_eq!(answered(&mut out_rx).await, (json!(1), json!("opened")));
        assert_eq!(answered(&mut out_rx).await, (json!(2), json!("closed")));
        // An error is an answer like any other, under the id of its request.
        tasks.after_the_last("chat:FERN", json!(4), &out_tx, None, async {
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
        opened(&open).follows("chat:FERN".to_owned(), follows, None);
        let idle = tokio::spawn(std::future::pending::<()>());
        opened(&open).follows("agent:PINE".to_owned(), idle, None);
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
        // What finishes opening only now ends at once, and is not put down.
        let (late_alive, late_ended) = oneshot::channel::<()>();
        let late = tokio::spawn(async move {
            let _alive = late_alive;
            std::future::pending::<()>().await;
        });
        opened(&open).follows(
            "chat:FERN".to_owned(),
            late,
            Some(chat::Source::of_nothing(true)),
        );
        assert!(late_ended.await.is_err());
        assert!(opened(&open).subscriptions.is_empty());
        assert!(opened(&open).chats.is_empty());
    }

    /// Requests that wait for their turn are not begun once the client has gone, wherever in
    /// their row they stand. What a phone registers for notifications is the exception: it is
    /// put down all the same.
    #[tokio::test]
    async fn what_waits_for_its_turn_ends_with_the_client() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        let (let_go, held) = oneshot::channel::<()>();
        let (let_register, registering) = oneshot::channel::<()>();
        let begun = Arc::new(AtomicBool::new(false));
        let under_way = tasks.under_way.clone();
        let slot = || under_way.clone().try_acquire_owned().ok();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, slot(), async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        // In the middle of the row: nothing but the one after it holds on to this one.
        let middle = begun.clone();
        tasks.after_the_last("chat:FERN", json!(2), &out_tx, slot(), async move {
            middle.store(true, Ordering::Relaxed);
            Ok(json!("opened again"))
        });
        tasks.after_the_last("chat:FERN", json!(3), &out_tx, slot(), async {
            Ok(json!("closed"))
        });
        tasks.after_the_last(PUSH, json!(4), &out_tx, slot(), async move {
            let _ = registering.await;
            Ok(json!("registered"))
        });
        assert_eq!(under_way.available_permits(), UNDER_WAY_MOST as usize - 4);
        drop(tasks);
        let _ = let_go.send(());
        let _ = let_register.send(());
        assert_eq!(answered(&mut out_rx).await, (json!(4), json!("registered")));
        drop(out_tx);
        assert_eq!(out_rx.recv().await, None);
        assert!(!begun.load(Ordering::Relaxed));
        // And every place is free again.
        assert_eq!(under_way.available_permits(), UNDER_WAY_MOST as usize);
    }

    /// A client may send a request and close its side at once (`nc -U`): what it asked for
    /// is answered all the same, for as long as something can be written to it.
    #[tokio::test]
    async fn what_is_under_way_is_answered_after_the_client_has_said_all() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        let under_way = tasks.under_way.clone();
        let (let_go, held) = oneshot::channel::<()>();
        let slot = under_way.clone().acquire_owned().await.ok();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, slot, async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        let slot = under_way.clone().acquire_owned().await.ok();
        tasks.start(json!(2), &out_tx, slot, false, async { Ok(json!("read")) });
        // The writer of a client that still listens.
        let (end_writer, writer_ends) = oneshot::channel::<()>();
        let mut writer = tokio::spawn(async move {
            let _ = writer_ends.await;
        });
        assert_eq!(answered(&mut out_rx).await, (json!(2), json!("read")));
        // One request is still under way: not done yet.
        assert_eq!(soon(all_answered(&under_way, &mut writer)).await, None);
        let _ = let_go.send(());
        assert_eq!(
            soon(all_answered(&under_way, &mut writer)).await,
            Some(false)
        );
        assert_eq!(answered(&mut out_rx).await, (json!(1), json!("opened")));

        // Nothing can be written to the client any more: no use waiting for what is under way.
        let (_never, held) = oneshot::channel::<()>();
        let slot = under_way.clone().acquire_owned().await.ok();
        tasks.after_the_last("chat:FERN", json!(3), &out_tx, slot, async move {
            let _ = held.await;
            Ok(json!("opened"))
        });
        let _ = end_writer.send(());
        assert_eq!(
            soon(all_answered(&under_way, &mut writer)).await,
            Some(true)
        );
    }

    /// The menu of a tab asks for what a client asks for: `agent.do` for the pane, with
    /// `lead` or `unlead`.
    #[test]
    fn the_app_itself_asks_to_lead_as_a_client_does() {
        let lead = lead_request("12", "3", true);
        assert_eq!(lead, json!({ "tab": "12", "pane": "3", "do": "lead" }));
        let (pane, key) = agent::key(&lead).expect("a pane");
        assert_eq!((pane.tab.as_str(), pane.pane.as_deref()), ("12", Some("3")));
        assert_eq!(key, "agent:12/3");
        assert_eq!(lead_request("12", "3", false)["do"], "unlead");
        let hello = ops::hello();
        let named = hello["operations"].as_array().expect("the operations");
        for name in ["agent.do.lead", "agent.do.unlead"] {
            assert!(named.iter().any(|known| known == name), "{name}");
        }
    }

    /// No more than a few requests of a client are under way at a time: the next one waits
    /// for a place, and the client is not read from meanwhile.
    #[tokio::test]
    async fn a_client_has_a_few_requests_under_way_and_no_more() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(32);
        let mut tasks = ConnectionTasks::default();
        let under_way = tasks.under_way.clone();
        let mut held = Vec::new();
        for number in 0..UNDER_WAY_MOST {
            let slot = soon(under_way.clone().acquire_owned()).await;
            assert!(slot.is_some(), "a place for request {number}");
            let (let_go, waits) = oneshot::channel::<()>();
            held.push(let_go);
            // Requests in a row count like any other: each has its place while it waits.
            let key = if number % 2 == 0 {
                "chat:FERN"
            } else {
                "chat:PINE"
            };
            let slot = slot.and_then(Result::ok);
            tasks.after_the_last(key, json!(number), &out_tx, slot, async move {
                let _ = waits.await;
                Ok(json!("done"))
            });
        }
        // All places are taken: the next request waits.
        assert!(soon(under_way.clone().acquire_owned()).await.is_none());
        // One is answered: there is a place again.
        let _ = held.remove(0).send(());
        assert_eq!(answered(&mut out_rx).await, (json!(0), json!("done")));
        assert!(soon(under_way.clone().acquire_owned()).await.is_some());

        // What is typed, and what waits for nothing, takes no place.
        for op in [
            "pane.write",
            "pane.run",
            "pane.detach",
            "pane.subscribe",
            "sessions",
            SEEN,
        ] {
            assert!(!starts_later(op), "{op}");
        }
        for op in [
            "chat.open",
            "chat.close",
            "agent.open",
            "agent.do",
            "chat.earlier",
        ] {
            assert!(starts_later(op), "{op}");
        }
        for op in ["agent.addon", "push.register", "push.activity", "file.put"] {
            assert!(starts_later(op), "{op}");
        }
        for op in ["agent.threads", "agent.thread", "agent.plan"] {
            assert!(starts_later(op), "{op}");
        }
    }

    async fn panics() -> OpResult {
        panic!("made for the test")
    }

    /// A request is answered also when what it started panics, and the requests after it
    /// are answered as ever.
    #[tokio::test]
    async fn a_request_that_panics_is_answered_too() {
        let (out_tx, mut out_rx) = mpsc::channel::<String>(16);
        let mut tasks = ConnectionTasks::default();
        tasks.after_the_last("chat:FERN", json!(1), &out_tx, None, panics());
        tasks.after_the_last("chat:FERN", json!(2), &out_tx, None, async {
            Ok(json!("closed"))
        });
        tasks.start(json!(3), &out_tx, None, false, panics());
        let mut codes = HashMap::new();
        for _ in 0..3 {
            let line = out_rx.recv().await.expect("an answer");
            let answer: Value = serde_json::from_str(&line).expect("a line of JSON");
            let id = answer["id"].as_u64().expect("an id");
            codes.insert(id, answer["error"]["code"].as_str().map(str::to_owned));
        }
        assert_eq!(codes[&1].as_deref(), Some("internal"));
        assert_eq!(codes[&2], None);
        assert_eq!(codes[&3].as_deref(), Some("internal"));
    }

    /// While a conversation is opened again, what is read of it (a picture, a step, an
    /// earlier part) is read from where it was: its place is known until the new one is.
    #[test]
    fn a_conversation_that_opens_again_can_be_read_meanwhile() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime");
        let follows = || runtime.spawn(std::future::pending::<()>());
        let mut open = Open::default();
        let key = "chat:FERN";
        open.follows(
            key.to_owned(),
            follows(),
            Some(chat::Source::of_nothing(true)),
        );
        let before = open.subscriptions[key].abort_handle();
        // It is opened again: nothing follows it for now, and it can still be read.
        open.opens_again(key);
        assert!(!open.subscriptions.contains_key(key));
        assert!(open.chats.get(key).is_some_and(chat::Source::is_here));
        // Opening it did not work: it stays readable as it was.
        open.opens_again(key);
        assert!(open.chats.contains_key(key));
        // Opened: read from the new place from now on.
        open.follows(
            key.to_owned(),
            follows(),
            Some(chat::Source::of_nothing(false)),
        );
        assert!(open.chats.get(key).is_some_and(|chat| !chat.is_here()));
        assert!(open.subscriptions.contains_key(key));
        // An agent that is followed has no such place, and leaves the others alone.
        open.follows("agent:FERN".to_owned(), follows(), None);
        assert_eq!(open.chats.len(), 1);
        // What followed before was ended.
        runtime.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
        });
        assert!(before.is_finished());
    }
}
