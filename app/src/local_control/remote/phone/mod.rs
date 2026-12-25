//! The phone's way in: Varp's own SSH server, scoped to the bridge, and
//! pairing a phone with this Mac by a code (protocol/PAIRING.md in the phone
//! app's repository). macOS Remote Login is not used.
//!
//! The server listens only while Remote Control is on (Settings > Remote Control; off
//! on a new Mac until it is turned on or a phone is paired). A phone that was paired
//! signs in with its key and gets the bridge, nothing else: no shell, no files, no
//! forwarding. Whether a key is paired is checked again for every channel, and removing a
//! phone ends its connections. Pairing is opened from Settings > Remote Control for three
//! minutes; a phone with the code, the six typed digits, or (on this Mac's own network) one
//! that found the Mac nearby, is let in only after the person, at the Mac, clicks the six
//! digits the phone shows among three that the Mac offers.

mod bonjour;
mod invite;
mod names;
mod notice;
mod route;
mod server;
mod store;

use std::sync::{Arc, LazyLock, Mutex};
use std::time::SystemTime;

use tokio::sync::{Notify, oneshot};

pub use invite::Invite;
pub(super) use route::register as route_register;
pub use store::Phone;

/// The port phones connect to.
pub const PORT: u16 = 8278;

/// A phone that showed the code and waits for the person's answer.
pub struct Request {
    pub name: String,
    pub code: String,
    /// The code and two others, in random order: the person clicks the one
    /// the phone shows, so a click without looking lets nobody in.
    pub choices: Vec<String>,
    /// Another phone asked with the same code while this one waited.
    pub contested: bool,
    /// Which request this is: a click meant for an earlier one does not answer it.
    round: u64,
    answer: Option<oneshot::Sender<Answer>>,
    /// The key of the phone, and what rings when it asks over another connection whether it is
    /// in yet ([`asks`]).
    key: String,
    asks: Arc<Notify>,
}

/// What the person did with a waiting phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Allow,
    Deny,
    /// Clicked a code the phone does not show.
    Mismatch,
    /// Nothing: the phone was gone first ([`gone`]).
    Gone,
}

/// A waiting phone as Settings > Remote Control shows it.
#[derive(Clone)]
pub struct Asking {
    pub name: String,
    pub choices: Vec<String>,
    pub contested: bool,
    /// Passed back with the click.
    pub round: u64,
}

#[derive(Default)]
struct State {
    invite: Option<Invite>,
    request: Option<Request>,
    /// Every signed-in connection: its number, the phone's key, and the handle that ends
    /// it. A connection takes itself out when it ends.
    live: Vec<(u64, String, russh::server::Handle)>,
    /// The server, while Remote Control is on.
    server: Option<tokio::task::AbortHandle>,
    /// Where connections that came by this Mac's key are handed to the server (route.rs).
    callers: Option<tokio::sync::mpsc::Sender<server::Caller>>,
    /// Whether the server listens, or why not.
    listening: Option<Result<u16, String>>,
    /// When the person last turned away a phone that found the Mac on the
    /// network: others are refused for a while, so nobody nearby can keep
    /// putting the question up.
    nearby_refused: Option<std::time::Instant>,
    /// The short code to type, while pairing is open, and how often a wrong
    /// one was tried: after `TYPED_TRIES` pairing closes.
    typed: Option<String>,
    typed_misses: u8,
    /// Wrong short codes by address: one address that keeps guessing is no longer heard,
    /// without closing pairing for the person's own phone.
    misses_by: Vec<(Option<std::net::IpAddr>, u8)>,
    /// How many phones were told the Mac's random value since pairing opened (`MOST_EXCHANGES`).
    exchanges: u8,
    /// Counts pairings opened and requests made; the pairing open now and the requests
    /// carry their number, so a request that ends late never closes a newer pairing.
    round: u64,
    invite_round: u64,
    /// What to type on a phone on another network: this Mac's VPN addresses, each
    /// with its name when the VPN's DNS has one. Looked up after pairing opens.
    away: Vec<String>,
}

/// Wrong short codes before pairing closes: one in 100,000 to guess it.
const TYPED_TRIES: u8 = 10;

/// Wrong short codes one address may type while pairing is open.
const TYPED_TRIES_EACH: u8 = 3;

/// How many phones that found the Mac themselves are told its random value while pairing is
/// open. One that asks, sees the digits would not match, leaves and asks again gets this
/// many tries at one in a million.
const MOST_EXCHANGES: u8 = 8;

/// How long a phone has to say the value it promised.
const EXCHANGE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// For how long a phone that waits for the click may be silent once its connection has ended. It
/// asks `check` over others, three seconds after the last one ended. On a poor line one that comes
/// to nothing takes a quarter of a minute, and two of them in a row are no sign that it is gone.
const ASKS_WITHIN: std::time::Duration = std::time::Duration::from_secs(45);

/// How long phones found on the network are refused after one was turned away.
const NEARBY_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

/// The bridge's runtime, where the server and its sessions live, and what serves a paired
/// phone's connection. Both replaced when the bridge starts again.
static RUNTIME: Mutex<Option<(tokio::runtime::Handle, super::BridgeSpawner)>> = Mutex::new(None);

fn runtime() -> Option<(tokio::runtime::Handle, super::BridgeSpawner)> {
    RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What Settings > Remote Control shows.
pub struct Snapshot {
    /// Remote Control is on: the server runs (or tries to).
    pub enabled: bool,
    pub invite: Option<Invite>,
    /// The six digits to type on the phone, while pairing is open.
    pub typed: Option<String>,
    /// This Mac's address on a VPN, to type with the six digits away from its Wi-Fi.
    pub away: Vec<String>,
    pub request: Option<Asking>,
    pub listening: Option<Result<u16, String>>,
    /// Whether the person has the way by key on (phones reach this Mac without a VPN),
    /// whether it runs, and why not when something is wrong.
    pub route: bool,
    pub route_runs: bool,
    pub route_problem: Option<String>,
    /// The phone that turned it on or off last, which of the two, and when (Unix seconds).
    pub route_by: Option<(String, bool, u64)>,
}

/// Something of the snapshot changed without a click in Settings: a phone turned the way by
/// key on or off, or it came up or got into trouble by itself.
pub fn changes() -> impl futures::Stream<Item = ()> {
    route::shown_changes()
}

pub fn snapshot() -> Snapshot {
    let mut state = state();
    if state
        .invite
        .as_ref()
        .is_some_and(|invite| invite.is_expired(SystemTime::now()))
        && state.request.is_none()
    {
        state.invite = None;
    }
    let enabled = state.server.is_some();
    let (route_runs, route_problem) = route::shown();
    Snapshot {
        enabled,
        route: store::folder().is_some_and(|folder| store::route_enabled(&folder)),
        route_runs,
        route_problem,
        route_by: store::folder().and_then(|folder| store::route_by(&folder)),
        typed: state.invite.as_ref().and(state.typed.clone()),
        away: if state.invite.is_some() {
            state.away.clone()
        } else {
            Vec::new()
        },
        invite: state.invite.clone(),
        request: state.request.as_ref().map(|request| Asking {
            name: request.name.clone(),
            choices: request.choices.clone(),
            contested: request.contested,
            round: request.round,
        }),
        listening: state.listening.clone(),
    }
}

/// Turns Remote Control on or off, and keeps the choice. Off: the port closes, the Mac is no
/// longer announced on the network, pairing closes and paired phones are disconnected; they
/// stay paired.
pub fn set_enabled(on: bool) -> Result<(), String> {
    let folder = store::folder().ok_or("no home folder")?;
    store::set_enabled(&folder, on)?;
    if on {
        listen();
    } else {
        stop_listening();
    }
    log::info!("Remote Control turned {}", if on { "on" } else { "off" });
    Ok(())
}

fn listen() {
    let Some((runtime, spawner)) = runtime() else {
        return;
    };
    let Some(folder) = store::folder() else {
        state().listening = Some(Err("no home folder".into()));
        return;
    };
    let mut state = state();
    if state
        .server
        .as_ref()
        .is_some_and(|server| !server.is_finished())
    {
        return;
    }
    match store::host_key(&folder) {
        Ok(key) => {
            let (callers, by_key) = tokio::sync::mpsc::channel(16);
            let server = runtime.spawn(server::run(key, folder.clone(), Some(spawner), by_key));
            state.server = Some(server.abort_handle());
            state.callers = Some(callers.clone());
            route::start(&runtime, folder, callers);
        }
        Err(error) => {
            log::warn!("phone server did not start: {error}");
            state.listening = Some(Err(error));
        }
    }
}

fn stop_listening() {
    let (server, live) = {
        let mut state = state();
        answer_locked(&mut state, Answer::Deny);
        state.invite = None;
        state.listening = None;
        state.callers = None;
        (state.server.take(), std::mem::take(&mut state.live))
    };
    route::stop();
    if let Some(server) = server {
        server.abort();
    }
    super::agent::many::stop_all();
    bonjour::withdraw();
    disconnect(
        live.into_iter().map(|(_, _, handle)| handle).collect(),
        "Remote Control is off",
    );
}

/// Turns the way by key on or off, and keeps the choice: with it on, paired phones reach
/// this Mac without a VPN, through a relay or directly (route.rs). Off: the key no longer
/// answers and the route service forgets this Mac; connections that came that way end.
pub fn set_route_enabled(on: bool) -> Result<(), String> {
    turn_route(on)?;
    // Done at this Mac: no phone's name stands beside it.
    if let Some(folder) = store::folder() {
        store::set_route_by(&folder, None);
    }
    Ok(())
}

fn turn_route(on: bool) -> Result<(), String> {
    let folder = store::folder().ok_or("no home folder")?;
    store::set_route_enabled(&folder, on)?;
    // Off: the service still has to hear of it, now or when it can be asked.
    store::set_route_off_untold(&folder, !on);
    let Some((runtime, _)) = runtime() else {
        return Ok(());
    };
    if on {
        if let Some(callers) = state().callers.clone() {
            route::start(&runtime, folder, callers);
        }
    } else {
        // The endpoint goes with it, and so does every connection that came by key.
        route::stop();
        route::forget(&runtime, folder);
    }
    log::info!("the way by key turned {}", if on { "on" } else { "off" });
    Ok(())
}

/// `route.set` over the bridge: a paired phone turns the way by key on or off for this Mac,
/// as the button in Settings does, and the person at the Mac is told. Turned off, the
/// choice is kept at once and the endpoint stops a moment later: a phone that came by key
/// still hears the answer.
pub(super) fn route_set(args: &serde_json::Value, phone: Option<&str>) -> Result<serde_json::Value, String> {
    let folder = store::folder().ok_or("no home folder")?;
    let (on, by) = route_wish(&folder, args, phone)?;
    let Some(name) = by else {
        return Ok(serde_json::json!({ "on": on, "changed": false }));
    };
    if on {
        turn_route(true)?;
    } else {
        store::set_route_enabled(&folder, false)?;
        // The service still has to hear of it, also when Varp ends before that moment is over.
        store::set_route_off_untold(&folder, true);
        match runtime() {
            Some((runtime, _)) => {
                let folder = folder.clone();
                runtime.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                    let _ = tokio::task::spawn_blocking(move || {
                        // Turned on again meanwhile, by another phone or at this Mac: what
                        // still runs goes on.
                        if store::route_enabled(&folder) { Ok(()) } else { turn_route(false) }
                    })
                    .await;
                });
            }
            None => turn_route(false)?,
        }
    }
    store::set_route_by(&folder, Some((&name, on)));
    route::shown_changed();
    log::info!(
        "the way by key was turned {} from the phone \u{201c}{name}\u{201d}",
        if on { "on" } else { "off" }
    );
    notice::tell(notice::Notice::Route(name, on));
    Ok(serde_json::json!({ "on": on, "changed": true }))
}

/// What `route.set` asks for and who asks: on or off, and the name of the paired phone when
/// that is a change; no name when it is so already. Nobody but a paired phone may ask.
fn route_wish(
    folder: &std::path::Path,
    args: &serde_json::Value,
    phone: Option<&str>,
) -> Result<(bool, Option<String>), String> {
    let on = args["on"].as_bool().ok_or("on: true or false")?;
    let name = phone
        .and_then(|key| store::phones(folder).into_iter().find(|phone| phone.key == key))
        .map(|phone| phone.name)
        .ok_or("only a paired phone turns this on or off")?;
    Ok((on, (store::route_enabled(folder) != on).then_some(name)))
}

/// While pairing is open: the SHA-256 of what a phone that scanned the code shows the route
/// service (`invite::route_pass`), and until when (Unix seconds).
fn open_pass() -> Option<(String, u64)> {
    let state = state();
    let invite = state.invite.as_ref()?;
    let until = invite.expires.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    if invite.is_expired(SystemTime::now()) {
        return None;
    }
    let pass = invite::route_pass(&invite.token);
    Some((invite::hex(ring::digest::digest(&ring::digest::SHA256, pass.as_bytes()).as_ref()), until))
}

/// Ends connections, on the bridge's runtime: called from Settings on the app's main
/// thread too, which has none.
fn disconnect(handles: Vec<russh::server::Handle>, why: &'static str) {
    if handles.is_empty() {
        return;
    }
    let Some(runtime) = tokio::runtime::Handle::try_current()
        .ok()
        .or_else(|| runtime().map(|(runtime, _)| runtime))
    else {
        return;
    };
    for handle in handles {
        runtime.spawn(async move {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, why.into(), "en".into())
                .await;
        });
    }
}

/// Opens pairing for three minutes with a fresh code, turning Remote Control on first.
pub fn open_pairing() -> Result<Invite, String> {
    let folder = store::folder().ok_or("no home folder")?;
    if state().server.is_none() {
        set_enabled(true)?;
    }
    let key = store::host_key(&folder)?;
    let mut token = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token)
        .map_err(|_| "no randomness".to_owned())?;
    let invite = Invite {
        mac_id: invite::mac_id(&store::blob(key.public_key())),
        token,
        port: PORT,
        expires: SystemTime::now() + invite::LIFETIME,
        name: mac_name(),
        addresses: addresses(),
        route: route::here(&folder),
    };
    let mut state = state();
    answer_locked(&mut state, Answer::Deny);
    state.invite = Some(invite.clone());
    state.round += 1;
    state.invite_round = state.round;
    state.typed = invite::new_typed_code();
    state.typed_misses = 0;
    state.misses_by.clear();
    state.exchanges = 0;
    state.away = Vec::new();
    drop(state);
    // The route service hears what a phone with this code will show it.
    route::changed();
    // A name lookup can take a moment: off the main thread.
    std::thread::spawn(|| {
        let away = away_addresses();
        self::state().away = away;
    });
    Ok(invite)
}

/// Whether pairing is open: a phone where the code was typed asks the Macs
/// nearby, to find the one that shows it.
pub fn pairing_open() -> bool {
    state()
        .invite
        .as_ref()
        .is_some_and(|invite| !invite.is_expired(SystemTime::now()))
}

/// A phone that is not paired may sign in only now: while pairing is open, or a phone's
/// request waits for the click (which may come a little after the code ends).
pub(super) fn takes_unpaired() -> bool {
    pairing_open() || state().request.is_some()
}

/// A phone asks whether it is in yet (`check`): the one that waits for the click still waits.
fn asks(key: &str) {
    if let Some(request) = state()
        .request
        .as_ref()
        .filter(|request| request.key == key)
    {
        request.asks.notify_one();
    }
}

/// Comes back when the phone that waits for the click is gone: its channel has ended, and it has
/// stopped asking over other connections too. A click would let in a phone that has thrown its
/// key away.
async fn gone<S>(stream: &mut S, asks: &Notify)
where
    S: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt as _;
    // It has said all it has to say: what is read here is the end of the channel.
    let mut more = [0u8; 32];
    while stream.read(&mut more).await.is_ok_and(|read| read > 0) {}
    while tokio::time::timeout(ASKS_WITHIN, asks.notified())
        .await
        .is_ok()
    {}
}

pub fn close_pairing() {
    let mut state = state();
    answer_locked(&mut state, Answer::Deny);
    state.invite = None;
}

/// The person turned the waiting phone away (the request `round`).
pub fn deny(round: u64) {
    let mut state = state();
    if state
        .request
        .as_ref()
        .is_some_and(|request| request.round == round)
    {
        answer_locked(&mut state, Answer::Deny);
    }
}

/// The person clicked one of the offered codes of request `round`: the phone is let in
/// only if it is the one the phone shows.
pub fn pick(round: u64, choice: &str) {
    let mut state = state();
    let Some(request) = state
        .request
        .as_ref()
        .filter(|request| request.round == round)
    else {
        return;
    };
    let answer = if same(choice.as_bytes(), request.code.as_bytes()) {
        Answer::Allow
    } else {
        Answer::Mismatch
    };
    answer_locked(&mut state, answer);
}

fn answer_locked(state: &mut State, answer: Answer) {
    if let Some(mut request) = state.request.take()
        && let Some(sender) = request.answer.take()
    {
        let _ = sender.send(answer);
    }
}

/// The code and two other six-digit codes, all different, in random order.
fn choices(code: &str, mut random: impl FnMut() -> u32) -> Vec<String> {
    let mut choices = vec![code.to_owned()];
    while choices.len() < 3 {
        let digits = format!("{:06}", random() % 1_000_000);
        let other = format!("{} {}", &digits[..3], &digits[3..]);
        if !choices.contains(&other) {
            choices.push(other);
        }
    }
    let at = random() as usize % 3;
    choices.swap(0, at);
    choices
}

fn random_u32() -> u32 {
    let mut bytes = [0u8; 4];
    // Without randomness the decoys are all the same and the loop above
    // would not end; the clock is good enough for decoys.
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_err() {
        return SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(7);
    }
    u32::from_be_bytes(bytes)
}

pub fn phones() -> Vec<Phone> {
    store::folder()
        .map(|folder| store::phones(&folder))
        .unwrap_or_default()
}

/// Forgets a phone and ends its sessions.
/// A new name for a paired phone, from Settings > Remote Control.
pub fn rename_phone(key: &str, name: &str) -> Result<(), String> {
    let folder = store::folder().ok_or("no home folder")?;
    store::rename(&folder, key, name)
}

/// Forgets a phone: its connections end, and what it registered for notifications and
/// Live Activities is forgotten.
pub fn remove_phone(key: &str) -> Result<(), String> {
    let folder = store::folder().ok_or("no home folder")?;
    store::remove(&folder, key)?;
    let ended: Vec<_> = {
        let mut state = state();
        let (ended, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut state.live)
            .into_iter()
            .partition(|(_, live, _)| live == key);
        state.live = kept;
        ended.into_iter().map(|(_, _, handle)| handle).collect()
    };
    disconnect(ended, "removed");
    route::changed();
    super::agent::many::stop_all();
    // Tests never reach the files of real phones.
    #[cfg(not(test))]
    super::push::forget_phone(key, store::phones(&folder).is_empty());
    Ok(())
}

/// Called when the bridge starts: the server starts on the bridge's runtime when Remote
/// Control is on, and ends with the runtime.
/// The bridge stops (its runtime goes, and the server with it): nothing is left that
/// claims to listen. Whether Remote Control is on stays as chosen.
pub(super) fn shutdown() {
    *RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    let mut state = state();
    answer_locked(&mut state, Answer::Deny);
    state.invite = None;
    state.listening = None;
    state.server = None;
    state.callers = None;
    state.live.clear();
    drop(state);
    route::stop();
    bonjour::withdraw();
}

pub(super) fn start(runtime: &tokio::runtime::Handle, spawner: super::BridgeSpawner) {
    notice::set(spawner.clone());
    *RUNTIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((runtime.clone(), spawner));
    let Some(folder) = store::folder() else {
        return;
    };
    if store::enabled(&folder) {
        listen();
    }
    // Turned off while the route service could not be asked: it hears of it now.
    if !store::route_enabled(&folder) && store::route_off_untold(&folder) {
        route::forget(runtime, folder);
    }
}

fn set_listening(result: Result<u16, String>) {
    state().listening = Some(result);
}

fn add_live(id: u64, key: String, handle: russh::server::Handle) {
    state().live.push((id, key, handle));
}

fn drop_live(id: u64) {
    state().live.retain(|(live, _, _)| *live != id);
}

/// How a phone asks to pair.
enum Way {
    /// It scanned the code: it knows the secret in it, and the Mac's key from it.
    Scanned([u8; 16]),
    /// It found the Mac on the network. It promised a random value (`invite::commitment`).
    Nearby([u8; 32]),
    /// The short code was typed there. The same promise.
    Typed(String, [u8; 32]),
}

/// What a phone from before the promise hears, which shows it after "Pairing did not work:".
const OLD_PHONE: &str = "update Varp on the phone, or scan the QR code";

/// Checks a pair request and waits for the person's answer. The answer line
/// for the phone. `stream` is the phone's channel: a phone that found the Mac itself is
/// told the Mac's random value there and says its own, before any digits are shown.
pub(super) async fn pair<S>(
    command: &str,
    phone_key: String,
    phone_blob: Vec<u8>,
    host_blob: Vec<u8>,
    peer: Option<std::net::IpAddr>,
    stream: &mut S,
) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let fail = |error: &str| serde_json::json!({ "ok": false, "error": error }).to_string();
    // A phone with the code the Mac shows, or one that found the Mac on the
    // network: that one needs no code, the six digits alone decide.
    // A phone where the short code was typed is let ask because of the digits; the six
    // matching digits decide there too.
    let (way, name) = if let Some((token, name)) = invite::parse_pair_command(command) {
        (Way::Scanned(token), name)
    } else if let Some((name, promised)) = invite::parse_nearby_command(command) {
        let Some(promised) = promised else {
            return fail(OLD_PHONE);
        };
        (Way::Nearby(promised), name)
    } else if let Some((digits, name, promised)) = invite::parse_code_command(command) {
        let Some(promised) = promised else {
            return fail(OLD_PHONE);
        };
        (Way::Typed(digits, promised), name)
    } else {
        return fail("request");
    };
    let nearby = matches!(way, Way::Nearby(_));
    let opened = {
        let mut state = state();
        // A phone that found the Mac nearby has no code: it is heard only while the
        // person has pairing open, and only from this Mac's own network.
        if nearby {
            if state
                .nearby_refused
                .is_some_and(|at| at.elapsed() < NEARBY_PAUSE)
            {
                return fail("denied");
            }
            if !peer.is_some_and(on_own_network) {
                log::info!("pairing: a phone asked from outside this Mac's network: {peer:?}");
                return fail("closed");
            }
        }
        let Some(invite) = state.invite.as_ref() else {
            return fail("closed");
        };
        if invite.is_expired(SystemTime::now()) {
            return fail("expired");
        }
        match &way {
            Way::Scanned(token) => {
                if !same(token, &invite.token) {
                    return fail("token");
                }
            }
            Way::Nearby(_) => {}
            Way::Typed(digits, _) => {
                let peer_misses = state
                    .misses_by
                    .iter()
                    .find(|(by, _)| *by == peer)
                    .map_or(0, |(_, misses)| *misses);
                if peer_misses >= TYPED_TRIES_EACH {
                    return fail("closed");
                }
                let right = state
                    .typed
                    .as_deref()
                    .is_some_and(|code| same(code.as_bytes(), digits.as_bytes()));
                if !right {
                    match state.misses_by.iter_mut().find(|(by, _)| *by == peer) {
                        Some((_, misses)) => *misses += 1,
                        None => state.misses_by.push((peer, 1)),
                    }
                    state.typed_misses += 1;
                    log::info!(
                        "pairing: a wrong short code was typed ({} of {TYPED_TRIES})",
                        state.typed_misses
                    );
                    if state.typed_misses >= TYPED_TRIES {
                        answer_locked(&mut state, Answer::Deny);
                        state.invite = None;
                        return fail("closed");
                    }
                    return fail("code");
                }
            }
        }
        if let Some(request) = state.request.as_mut() {
            // Someone else has the code too: the person is warned.
            request.contested = true;
            return fail("busy");
        }
        if !matches!(way, Way::Scanned(_)) {
            // Whoever asks learns the Mac's random value and could leave, to ask again until
            // the digits come out as wanted: only so many get that far while pairing is open.
            if state.exchanges >= MOST_EXCHANGES {
                log::info!(
                    "pairing: too many phones asked and left; only the QR code is taken now"
                );
                return fail("closed");
            }
            state.exchanges += 1;
        }
        state.invite_round
    };
    let code = match &way {
        Way::Scanned(token) => invite::code(&host_blob, &phone_blob, token),
        Way::Nearby(promised) | Way::Typed(_, promised) => {
            match exchange(stream, &host_blob, &phone_blob, promised).await {
                Some(code) => code,
                None => {
                    log::info!("pairing: a phone did not keep its promise, or left");
                    return fail("late");
                }
            }
        }
    };
    let asks = Arc::new(Notify::new());
    let (receiver, expires, round) = {
        let mut state = state();
        // The exchange took a moment: pairing may have ended, or another phone got there first.
        let Some(invite) = state
            .invite
            .as_ref()
            .filter(|_| state.invite_round == opened)
        else {
            return fail("closed");
        };
        if invite.is_expired(SystemTime::now()) {
            return fail("expired");
        }
        let expires = invite.expires;
        if let Some(request) = state.request.as_mut() {
            request.contested = true;
            return fail("busy");
        }
        let (sender, receiver) = oneshot::channel();
        state.round += 1;
        let round = state.round;
        state.request = Some(Request {
            name: name.clone(),
            choices: choices(&code, random_u32),
            code,
            contested: false,
            round,
            answer: Some(sender),
            key: phone_key.clone(),
            asks: asks.clone(),
        });
        (receiver, expires, round)
    };
    log::info!("pairing: \u{201c}{name}\u{201d} showed the code and waits");
    notice::tell(notice::Notice::Asking(name.clone()));
    // The person gets the rest of the code's three minutes and one more.
    let wait = expires
        .duration_since(SystemTime::now())
        .unwrap_or_default()
        + std::time::Duration::from_secs(60);
    let answer = tokio::select! {
        biased;
        answer = tokio::time::timeout(wait, receiver) => match answer {
            Ok(Ok(answer)) => answer,
            _ => Answer::Deny,
        },
        _ = gone(stream, &asks) => Answer::Gone,
    };
    {
        // Any answer ends pairing: the code is used up.
        // Only this request, and the pairing it came in on: the person may have opened
        // pairing again meanwhile, and another phone may be asking.
        let mut state = state();
        if state
            .request
            .as_ref()
            .is_some_and(|request| request.round == round)
        {
            state.request = None;
        }
        if state.invite_round == opened {
            state.invite = None;
        }
        if nearby && matches!(answer, Answer::Deny | Answer::Mismatch) {
            state.nearby_refused = Some(std::time::Instant::now());
        }
    }
    log::info!("pairing: it ended with {answer:?}");
    match answer {
        Answer::Allow => {}
        Answer::Deny | Answer::Gone => return fail("denied"),
        Answer::Mismatch => return fail("mismatch"),
    }
    let saved = store::folder()
        .ok_or_else(|| "no home folder".to_owned())
        .and_then(|folder| store::add(&folder, &phone_key, &name));
    match saved {
        Ok(()) => {
            log::info!("pairing: \u{201c}{name}\u{201d} is paired");
            notice::tell(notice::Notice::Paired(name.clone()));
            // Tests never reach real phones.
            #[cfg(not(test))]
            super::push::paired(&name);
            // One that found this Mac nearby knows only its addresses on this network.
            serde_json::json!({
                "ok": true,
                "mac": mac_name(),
                "addresses": addresses(),
                // Where it is reached by its key, while that is on (route.rs).
                "route": store::folder().and_then(|folder| route::here(&folder)).map(|route| route.ticket()),
            })
            .to_string()
        }
        Err(error) => {
            log::warn!("could not keep the paired phone: {error}");
            fail("save")
        }
    }
}

/// The Mac says its random value, the phone says the one it promised: the six digits for
/// both screens, or `None` when the phone left, took too long or said another value than
/// it promised.
async fn exchange<S>(
    stream: &mut S,
    host_blob: &[u8],
    phone_blob: &[u8],
    promised: &[u8; 32],
) -> Option<String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut mine = [0u8; invite::NONCE];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut mine).ok()?;
    let said = serde_json::json!({ "nonce": invite::hex(&mine) });
    stream
        .write_all(format!("{said}\n").as_bytes())
        .await
        .ok()?;
    stream.flush().await.ok()?;
    let line = tokio::time::timeout(EXCHANGE_WAIT, async {
        // One short line; a phone that sends more is not waited for.
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while line.len() <= invite::NONCE * 2 + 2 {
            if stream.read(&mut byte).await.ok()? == 0 {
                return None;
            }
            if byte[0] == b'\n' {
                return String::from_utf8(line).ok();
            }
            line.push(byte[0]);
        }
        None
    })
    .await
    .ok()??;
    let theirs = invite::unhex::<{ invite::NONCE }>(line.trim())?;
    if !same(&invite::commitment(phone_blob, &theirs), promised) {
        return None;
    }
    Some(invite::matched_code(host_blob, phone_blob, &theirs, &mine))
}

/// Equal in constant time.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The Mac's name as Sharing settings show it.
pub(crate) fn mac_name() -> String {
    static NAME: Named = Mutex::new(None);
    now_and_then(&NAME, "ComputerName").unwrap_or_else(|| "Mac".to_owned())
}

/// Its name on the network, without `.local`.
fn local_name() -> Option<String> {
    static NAME: Named = Mutex::new(None);
    now_and_then(&NAME, "LocalHostName")
}

type Named = Mutex<Option<(std::time::Instant, Option<String>)>>;

/// Asked of the system at most once a minute: every `check` answers with it.
fn now_and_then(name: &Named, key: &str) -> Option<String> {
    let mut name = name.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((at, known)) = name.as_ref()
        && at.elapsed() < std::time::Duration::from_secs(60)
    {
        return known.clone();
    }
    let fresh = scutil(key);
    *name = Some((std::time::Instant::now(), fresh.clone()));
    fresh
}

fn scutil(key: &str) -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", key])
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}

/// Where a phone may reach this Mac: the IPv4 addresses of its network
/// interfaces that are up (Wi-Fi and Ethernet first, then VPNs), then its
/// `.local` name.
pub(super) fn addresses() -> Vec<String> {
    let mut addresses: Vec<String> = interface_addresses()
        .into_iter()
        .map(|(_, ip)| ip)
        .collect();
    addresses.dedup();
    addresses.truncate(7);
    if let Some(name) = local_name() {
        addresses.push(format!("{name}.local"));
    }
    addresses
}

/// The addresses Bonjour tells the network: Wi-Fi and Ethernet only, not this Mac's VPN
/// addresses.
fn lan_addresses() -> Vec<String> {
    let mut addresses: Vec<String> = interface_addresses()
        .into_iter()
        .filter(|(rank, _)| *rank == 0)
        .map(|(_, ip)| ip)
        .collect();
    addresses.dedup();
    addresses.truncate(7);
    addresses
}

/// Whether an address is on one of this Mac's own networks (Wi-Fi, Ethernet; not a VPN),
/// or is this Mac.
fn on_own_network(peer: std::net::IpAddr) -> bool {
    let peer = peer.to_canonical();
    if peer.is_loopback() {
        return true;
    }
    local_networks().into_iter().any(|(address, mask)| {
        masked(address, mask) == masked(peer, mask) && masked(peer, mask).is_some()
    })
}

fn masked(address: std::net::IpAddr, mask: std::net::IpAddr) -> Option<u128> {
    match (address, mask) {
        (std::net::IpAddr::V4(a), std::net::IpAddr::V4(m)) => {
            Some(u128::from(u32::from(a) & u32::from(m)))
        }
        (std::net::IpAddr::V6(a), std::net::IpAddr::V6(m)) => {
            Some((u128::from(a) & u128::from(m)) | (1 << 127))
        }
        _ => None,
    }
}

/// Addresses and netmasks of the Wi-Fi and Ethernet interfaces that are up, IPv4 and IPv6.
fn local_networks() -> Vec<(std::net::IpAddr, std::net::IpAddr)> {
    let mut found = Vec::new();
    // SAFETY: getifaddrs gives a list freed with freeifaddrs; each address is read as the
    // family it says it is.
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) != 0 {
            return found;
        }
        let mut item = list;
        while !item.is_null() {
            let entry = &*item;
            item = entry.ifa_next;
            if entry.ifa_addr.is_null()
                || entry.ifa_netmask.is_null()
                || entry.ifa_flags as i32 & libc::IFF_UP == 0
            {
                continue;
            }
            let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy();
            if !(name.starts_with("en") || name.starts_with("bridge")) {
                continue;
            }
            let read = |pointer: *const libc::sockaddr| -> Option<std::net::IpAddr> {
                match i32::from((*pointer).sa_family) {
                    libc::AF_INET => {
                        let address = &*(pointer as *const libc::sockaddr_in);
                        Some(std::net::Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr)).into())
                    }
                    libc::AF_INET6 => {
                        let address = &*(pointer as *const libc::sockaddr_in6);
                        Some(std::net::Ipv6Addr::from(address.sin6_addr.s6_addr).into())
                    }
                    _ => None,
                }
            };
            if let (Some(address), Some(mask)) = (read(entry.ifa_addr), read(entry.ifa_netmask))
                && address.is_ipv4() == mask.is_ipv4()
            {
                found.push((address, mask));
            }
        }
        libc::freeifaddrs(list);
    }
    found
}

/// This Mac's addresses on VPNs (tunnel interfaces), each as "name (ip)" when a
/// reverse lookup names it, which VPNs with their own DNS answer; else the IP.
fn away_addresses() -> Vec<String> {
    interface_addresses()
        .into_iter()
        .filter(|(rank, _)| *rank == 1)
        .map(|(_, ip)| match reverse_name(&ip) {
            Some(name) => format!("{name} ({ip})"),
            None => ip,
        })
        .take(3)
        .collect()
}

fn reverse_name(ip: &str) -> Option<String> {
    let ip: std::net::Ipv4Addr = ip.parse().ok()?;
    // SAFETY: a zeroed sockaddr_in is valid; getnameinfo writes at most host.len() bytes.
    let mut address: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    #[cfg(target_os = "macos")]
    {
        address.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
    }
    address.sin_family = libc::AF_INET as libc::sa_family_t;
    address.sin_addr = libc::in_addr {
        s_addr: u32::from(ip).to_be(),
    };
    let mut host = [0 as libc::c_char; 256];
    let result = unsafe {
        libc::getnameinfo(
            &address as *const libc::sockaddr_in as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            host.as_mut_ptr(),
            host.len() as libc::socklen_t,
            std::ptr::null_mut(),
            0,
            libc::NI_NAMEREQD,
        )
    };
    if result != 0 {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(host.as_ptr()) }
        .to_string_lossy()
        .trim_end_matches('.')
        .to_owned();
    (!name.is_empty() && name.parse::<std::net::IpAddr>().is_err()).then_some(name)
}

/// IPv4 addresses of the interfaces that are up, ranked: 0 Wi-Fi and Ethernet,
/// 1 tunnels (VPNs), 2 the rest.
fn interface_addresses() -> Vec<(u8, String)> {
    let mut found: Vec<(u8, String)> = Vec::new();
    unsafe {
        let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut list) == 0 {
            let mut item = list;
            while !item.is_null() {
                let entry = &*item;
                item = entry.ifa_next;
                let flags = entry.ifa_flags as i32;
                if entry.ifa_addr.is_null()
                    || flags & libc::IFF_UP == 0
                    || flags & libc::IFF_LOOPBACK != 0
                    || i32::from((*entry.ifa_addr).sa_family) != libc::AF_INET
                {
                    continue;
                }
                let address = &*(entry.ifa_addr as *const libc::sockaddr_in);
                let ip = std::net::Ipv4Addr::from(u32::from_be(address.sin_addr.s_addr));
                if ip.is_link_local() {
                    continue;
                }
                let name = std::ffi::CStr::from_ptr(entry.ifa_name).to_string_lossy();
                let rank = if name.starts_with("en") {
                    0
                } else if name.starts_with("utun") {
                    1
                } else {
                    2
                };
                found.push((rank, ip.to_string()));
            }
            libc::freeifaddrs(list);
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_is_among_three_different_choices() {
        let mut next = [5u32, 5, 123_456, 999_999_999, 2].into_iter();
        let choices = choices("042 917", || next.next().unwrap_or(1));
        assert_eq!(choices.len(), 3);
        assert!(choices.contains(&"042 917".to_owned()));
        assert!(choices.contains(&"000 005".to_owned()));
        assert!(choices.contains(&"123 456".to_owned()));
        // 999_999_999 % 3 == 0: the code stays first; the repeated 5 was skipped.
        assert_eq!(choices[0], "042 917");
    }

    #[test]
    fn only_a_paired_phone_turns_the_way_by_key_on_or_off() {
        let folder = std::env::temp_dir().join(format!("varp-route-wish-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let phone = Phone { key: "ssh-ed25519 AAAAfern".to_owned(), name: "FERN".to_owned(), paired: 1, seen: 1, route: None };
        store::save_phones(&folder, &[phone]).expect("the phones are written");
        let on = serde_json::json!({ "on": true });
        let off = serde_json::json!({ "on": false });
        // Not from the Mac's own socket, not from a key that is not paired, not without saying which.
        assert!(route_wish(&folder, &on, None).is_err());
        assert!(route_wish(&folder, &on, Some("ssh-ed25519 AAAApine")).is_err());
        assert!(route_wish(&folder, &serde_json::json!({}), Some("ssh-ed25519 AAAAfern")).is_err());
        // Off until somebody turns it on: asking for off changes nothing, asking for on does.
        assert_eq!(route_wish(&folder, &off, Some("ssh-ed25519 AAAAfern")), Ok((false, None)));
        assert_eq!(route_wish(&folder, &on, Some("ssh-ed25519 AAAAfern")), Ok((true, Some("FERN".to_owned()))));
        store::set_route_enabled(&folder, true).expect("the choice is written");
        assert_eq!(route_wish(&folder, &on, Some("ssh-ed25519 AAAAfern")), Ok((true, None)));
        assert_eq!(route_wish(&folder, &off, Some("ssh-ed25519 AAAAfern")), Ok((false, Some("FERN".to_owned()))));
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// The question is withdrawn when the phone is gone, and not before: a phone whose connection
    /// broke asks over others whether it is in, and still gets there by the click.
    #[tokio::test(start_paused = true)]
    async fn a_phone_that_still_asks_is_not_gone() {
        const MINUTE: std::time::Duration = std::time::Duration::from_secs(60);
        let asks = Notify::new();
        let (mut mac, phone) = tokio::io::duplex(64);
        // It waits for the click on its own channel, and has nothing to say.
        let waits = tokio::time::timeout(10 * MINUTE, gone(&mut mac, &asks)).await;
        assert!(waits.is_err());
        drop(phone);
        let broke = tokio::time::Instant::now();
        let asking = async {
            for _ in 0..12 {
                tokio::time::sleep(MINUTE / 6).await;
                asks.notify_one();
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            _ = gone(&mut mac, &asks) => {}
            _ = asking => {}
        }
        let lasted = broke.elapsed();
        let last = 2 * MINUTE + ASKS_WITHIN;
        assert!(lasted >= last && lasted < last + MINUTE / 6, "{lasted:?}");
    }

    #[test]
    fn a_decoy_never_repeats_the_code() {
        let mut next = [42_917u32, 42_917, 1, 2, 1].into_iter();
        let choices = choices("042 917", || next.next().unwrap_or(3));
        assert_eq!(choices.iter().filter(|c| *c == "042 917").count(), 1);
        assert_eq!(choices[1], "042 917");
    }
}
