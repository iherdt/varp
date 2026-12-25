//! The way to this Mac by its key, without a VPN (protocol/ROUTE.md in the phone apps'
//! repository). Off until the person turns it on in Settings > Remote Control, and it runs
//! only while Remote Control is on.
//!
//! This Mac has a second key of its own for it. With that key it is reached through a relay,
//! and directly once both sides have found each other, by those on its list: the ids its
//! paired phones said, and any phone while pairing is open. What a phone opens here is handed
//! to the same server as a connection to the port (server.rs), which asks for the pairing key
//! as always. It comes from an address that is on no network ([`address_of`]), so it never
//! counts as one from this Mac's own network.
//!
//! The relay lets in only whom the route service names. This Mac tells the service its list,
//! signed with its key: at the start, whenever the list changes, while pairing is open (with
//! what a phone that scanned the code shows the service), and now and then. The service
//! answers where the relay is.

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use iroh::endpoint::presets;
use iroh::{Endpoint, RelayMap, RelayMode, RelayUrl, SecretKey};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;

use super::server::Caller;
use super::{invite, names, store};

/// The route service: who may use the relay, and where the relay is.
const SERVICE: &str = "https://route.getvarp.app";
/// What both sides speak on this way: streams that carry the phone's SSH connection.
const ALPN: &[u8] = b"varp/route/1";
/// What a phone writes first on every stream it opens.
const OPENS: u8 = b'V';
/// The most devices the service takes from one computer.
const MOST_DEVICES: usize = 32;
/// How long the service has to answer.
const SERVICE_ANSWERS: Duration = Duration::from_secs(10);
/// The list is said again this often, so the service does not forget a Mac that is in use.
const SAID_AGAIN: Duration = Duration::from_secs(12 * 3600);

struct Running {
    /// The task, and what ends it: told once, it closes the endpoint, which ends every
    /// connection that came by key, and returns.
    task: Option<(Arc<Notify>, tokio::task::AbortHandle)>,
    /// This Mac on the way by key, once it is known where the relay is.
    route: Option<invite::Route>,
    /// Why it does not work right now, in words for Settings.
    problem: Option<String>,
}

static RUNNING: Mutex<Running> = Mutex::new(Running {
    task: None,
    route: None,
    problem: None,
});

fn running() -> std::sync::MutexGuard<'static, Running> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Changes what is known of the run that `mine` ends, unless it was stopped meanwhile: one
/// that is on its way out says nothing about the one started after it.
fn note(mine: &Arc<Notify>, change: impl FnOnce(&mut Running)) {
    let mut running = running();
    if running.task.as_ref().is_some_and(|(stop, _)| Arc::ptr_eq(stop, mine)) {
        change(&mut running);
        drop(running);
        shown_changed();
    }
}

/// Counts what changed of what Settings shows: the page draws itself again when a phone turned
/// this on or off, or when it comes up or gets into trouble by itself.
fn shown_bell() -> &'static watch::Sender<u64> {
    static BELL: OnceLock<watch::Sender<u64>> = OnceLock::new();
    BELL.get_or_init(|| watch::Sender::new(0))
}

pub(super) fn shown_changed() {
    shown_bell().send_modify(|count| *count = count.wrapping_add(1));
}

/// One item for every change since the last, several at once as one.
pub(super) fn shown_changes() -> impl futures::Stream<Item = ()> {
    futures::stream::unfold(shown_bell().subscribe(), |mut bell| async move {
        bell.changed().await.ok()?;
        Some(((), bell))
    })
}

/// Woken when the list, or whether pairing is open, changed.
fn changed_bell() -> &'static Notify {
    static BELL: OnceLock<Notify> = OnceLock::new();
    BELL.get_or_init(Notify::new)
}

/// The list of who is let in, or whether pairing is open, changed: the service hears it.
pub(super) fn changed() {
    changed_bell().notify_one();
    shown_changed();
}

/// This Mac on the way by key, while that runs.
pub(super) fn route() -> Option<invite::Route> {
    running().route.clone()
}

/// This Mac on the way by key, as its phones are told. None while the person has it off, also in
/// the moment before its run has ended. While it is starting it is what it will be: a phone that
/// asks just then must not take "starting" for "off" and forget the way.
pub(super) fn here(folder: &Path) -> Option<invite::Route> {
    if !store::route_enabled(folder) {
        return None;
    }
    route().or_else(|| {
        let key = SecretKey::from_bytes(&store::route_key(folder).ok()?);
        Some(invite::Route {
            id: *key.public().as_bytes(),
            relay: store::route_relay(folder)?,
        })
    })
}

/// What Settings shows of it: whether it runs, and why not when something is wrong.
pub(super) fn shown() -> (bool, Option<String>) {
    let running = running();
    (running.route.is_some(), running.problem.clone())
}

/// Starts it on the server's runtime when the person has it on and it does not run yet.
pub(super) fn start(runtime: &tokio::runtime::Handle, folder: PathBuf, callers: mpsc::Sender<Caller>) {
    if !store::route_enabled(&folder) {
        return;
    }
    let mut running = running();
    if running.task.as_ref().is_some_and(|(_, task)| !task.is_finished()) {
        return;
    }
    let stop = Arc::new(Notify::new());
    let task = runtime.spawn(run(folder, callers, stop.clone())).abort_handle();
    running.task = Some((stop, task));
    running.route = None;
    running.problem = None;
    drop(running);
    shown_changed();
}

/// Ends it: the key no longer answers, and every connection that came by it ends.
pub(super) fn stop() {
    let mut running = running();
    if let Some((stop, _)) = running.task.take() {
        stop.notify_one();
    }
    running.route = None;
    running.problem = None;
    drop(running);
    shown_changed();
}

/// The person turned it off: the service forgets this Mac and its list. When it cannot be told
/// now, it is told at the next start.
pub(super) fn forget(runtime: &tokio::runtime::Handle, folder: PathBuf) {
    store::set_route_off_untold(&folder, true);
    runtime.spawn(async move {
        let Ok(key) = store::route_key(&folder) else {
            return;
        };
        // Tried a few times: a service that still lists this Mac would keep its phones on
        // the relay, though this Mac no longer answers them.
        for wait in [0, 5, 30] {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            // Turned on again meanwhile: the list that is said now stands.
            if store::route_enabled(&folder) {
                return;
            }
            match say(&folder, &SecretKey::from_bytes(&key), true).await {
                Ok(_) => return store::set_route_off_untold(&folder, false),
                Err(error) => log::info!("route: the service was not told that it is off: {error}"),
            }
        }
    });
}

/// An address for a caller that came by key: of the range that leads nowhere (100::/64),
/// with the start of its id, so the server's counts by address are counts by caller. No
/// network of this Mac has such an address, so the caller is never taken for one nearby.
pub(super) fn address_of(id: &[u8; 32]) -> IpAddr {
    let mut address = [0u8; 16];
    address[0] = 0x01;
    address[8..].copy_from_slice(&id[..8]);
    IpAddr::V6(address.into())
}

/// How one stretch of it ended.
enum Ended {
    /// The person turned it off, or Remote Control ended.
    Stopped,
    /// The relay is somewhere else now: started anew there.
    Moved,
}

async fn run(folder: PathBuf, callers: mpsc::Sender<Caller>, stop: Arc<Notify>) {
    let key = match store::route_key(&folder) {
        Ok(key) => SecretKey::from_bytes(&key),
        Err(error) => return note(&stop, |running| running.problem = Some(error)),
    };
    loop {
        match once(&folder, &key, &callers, &stop).await {
            Ok(Ended::Stopped) => return,
            Ok(Ended::Moved) => note(&stop, |running| running.route = None),
            Err(error) => {
                log::warn!("route: {error}");
                note(&stop, |running| {
                    running.route = None;
                    running.problem = Some(error);
                });
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                    _ = stop.notified() => return,
                }
            }
        }
    }
}

/// Runs until it is stopped, the relay moves or the endpoint ends.
async fn once(
    folder: &Path,
    key: &SecretKey,
    callers: &mpsc::Sender<Caller>,
    stop: &Arc<Notify>,
) -> Result<Ended, String> {
    // The service first: it says where the relay is, and the relay lets this Mac in only
    // when the service knows it. When it does not answer, the relay it named last is used:
    // it knows this Mac from then.
    let mut wait = Duration::from_secs(2);
    let relay = loop {
        let said = tokio::select! {
            said = say(folder, key, false) => said,
            _ = stop.notified() => return Ok(Ended::Stopped),
        };
        match said {
            Ok(relay) => {
                store::set_route_relay(folder, &relay);
                break relay;
            }
            Err(error) => {
                if let Some(relay) = store::route_relay(folder) {
                    log::info!("route: the service did not answer ({error}); the relay it named last is used");
                    changed();
                    break relay;
                }
                note(stop, |running| {
                    running.problem = Some(format!("the route service did not answer: {error}"));
                });
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = stop.notified() => return Ok(Ended::Stopped),
                }
                wait = (wait * 2).min(Duration::from_secs(300));
            }
        }
    };
    let url = RelayUrl::from_str(&relay).map_err(|error| format!("the relay's address {relay}: {error}"))?;
    // Minimal: no lookup service is told about this Mac, and none is asked.
    let endpoint = Endpoint::builder(presets::Minimal)
        .secret_key(key.clone())
        .relay_mode(RelayMode::Custom(RelayMap::from(url)))
        .dns_resolver(names::of_the_system())
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .map_err(|error| format!("no endpoint: {error}"))?;
    let here = invite::Route {
        id: *endpoint.id().as_bytes(),
        relay: relay.clone(),
    };
    note(stop, |running| {
        running.route = Some(here);
        running.problem = None;
    });
    log::info!("route: this Mac takes its phones by its key, through {relay}");

    // Everything started here ends with this function.
    let mut tasks = JoinSet::new();
    let (moved_tx, mut moved) = mpsc::channel::<String>(1);
    {
        let (folder, key, relay, stop) = (folder.to_owned(), key.clone(), relay.clone(), stop.clone());
        tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = changed_bell().notified() => {}
                    _ = tokio::time::sleep(SAID_AGAIN) => {}
                }
                // Several changes at once are said once.
                tokio::time::sleep(Duration::from_millis(300)).await;
                match say(&folder, &key, false).await {
                    Ok(now) if now != relay => {
                        store::set_route_relay(&folder, &now);
                        let _ = moved_tx.send(now).await;
                        return;
                    }
                    Ok(_) => note(&stop, |running| running.problem = None),
                    Err(error) => {
                        log::info!("route: the list was not said: {error}");
                        note(&stop, |running| {
                            running.problem = Some(format!("the route service did not answer: {error}"));
                        });
                        // Tried again in a while, also when nothing changes.
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        changed();
                    }
                }
            }
        });
    }
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else {
                    return Err("the endpoint ended".to_owned());
                };
                while tasks.try_join_next().is_some() {}
                tasks.spawn(take(incoming, folder.to_owned(), callers.clone()));
            }
            now = moved.recv() => {
                log::info!("route: the relay moved to {}", now.unwrap_or_default());
                endpoint.close().await;
                return Ok(Ended::Moved);
            }
            _ = stop.notified() => {
                // Closing ends every connection that came by key: the streams the server
                // still holds would keep them alive otherwise.
                endpoint.close().await;
                return Ok(Ended::Stopped);
            }
        }
    }
}

/// Whether a caller is let in right now: one of the paired phones, or anyone while pairing
/// is open (the server lets such a one only ask to be paired).
fn lets_in(folder: &Path, id: &str) -> bool {
    store::routes(folder).iter().any(|listed| listed == id) || super::takes_unpaired()
}

/// One caller: every stream it opens is a connection for the server.
async fn take(incoming: iroh::endpoint::Incoming, folder: PathBuf, callers: mpsc::Sender<Caller>) {
    let Ok(connection) = incoming.await else {
        return;
    };
    let id = connection.remote_id();
    let name = id.to_string();
    if !lets_in(&folder, &name) {
        log::info!("route: a caller that is not on the list was turned away");
        connection.close(1u32.into(), b"not on the list");
        return;
    }
    loop {
        let Ok((send, mut recv)) = connection.accept_bi().await else {
            return;
        };
        // Asked again for every stream: a phone taken off the list opens nothing more.
        if !lets_in(&folder, &name) {
            connection.close(1u32.into(), b"not on the list");
            return;
        }
        let mut first = [0u8; 1];
        let opened = tokio::time::timeout(Duration::from_secs(10), recv.read_exact(&mut first)).await;
        if !matches!(opened, Ok(Ok(_))) || first[0] != OPENS {
            continue;
        }
        let caller = Caller {
            stream: Box::new(tokio::io::join(recv, send)),
            peer: address_of(id.as_bytes()),
            route: Some(name.clone()),
        };
        if callers.send(caller).await.is_err() {
            return;
        }
    }
}

/// What this Mac signs for the service: every field of its saying, one to a line.
fn saying(id: &str, time: u64, devices: &[String], pass: Option<&(String, u64)>, off: bool) -> String {
    let (pass, until) = pass.map_or((String::new(), 0), |(pass, until)| (pass.clone(), *until));
    [
        "varp-route computer v1".to_owned(),
        id.to_owned(),
        time.to_string(),
        devices.join(","),
        pass,
        until.to_string(),
        if off { "off" } else { "on" }.to_owned(),
    ]
    .join("\n")
}

fn service() -> &'static http_client::Client {
    static CLIENT: OnceLock<http_client::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        http_client::Client::from_client_builder(builder).unwrap_or_else(|_| http_client::Client::new_external())
    })
}

/// Tells the service this Mac's list (or, with `off`, that it has none any more). The
/// relay's address, as the service answers it.
async fn say(folder: &Path, key: &SecretKey, off: bool) -> Result<String, String> {
    // One at a time and each with a later time than the one before: the service takes
    // nothing older than what it has, so "off" and a list that follows it cannot change places.
    static LAST: tokio::sync::Mutex<u64> = tokio::sync::Mutex::const_new(0);
    let mut last = LAST.lock().await;
    let id = key.public().to_string();
    let time = store::now().max(*last + 1);
    *last = time;
    let mut devices = if off { Vec::new() } else { store::routes(folder) };
    devices.truncate(MOST_DEVICES);
    let pass = if off { None } else { super::open_pass() };
    let signature = key.sign(saying(&id, time, &devices, pass.as_ref(), off).as_bytes());
    let mut body = json!({
        "id": id,
        "time": time,
        "devices": devices,
        "sig": invite::hex(&signature.to_bytes()),
    });
    if let Some((pass, until)) = &pass {
        body["pass"] = json!(pass);
        body["pass_until"] = json!(until);
    }
    if off {
        body["off"] = json!(true);
    }
    let response = service()
        .post(format!("{SERVICE}/v1/computer"))
        .timeout(SERVICE_ANSWERS)
        .json(&body)
        .send()
        .await
        .map_err(|_| "it could not be reached".to_owned())?;
    let status = response.status().as_u16();
    let said: Value = response.json().await.unwrap_or_default();
    if status != 200 {
        let why = said["error"].as_str().unwrap_or("no reason given");
        return Err(format!("it said no ({status}, {why})"));
    }
    if off {
        return Ok(String::new());
    }
    said["relay"]
        .as_str()
        .filter(|relay| relay.starts_with("https://"))
        .map(str::to_owned)
        .ok_or_else(|| "it did not say where the relay is".to_owned())
}

/// `route.register` over the bridge: a paired phone says its id on the way by key, and hears
/// this Mac's ticket; none while the way by key is off.
pub(in crate::local_control::remote) fn register(args: &Value, phone: Option<&str>) -> Result<Value, &'static str> {
    let id = args["id"]
        .as_str()
        .filter(|id| invite::unhex::<32>(id).is_some() && !id.bytes().any(|byte| byte.is_ascii_uppercase()))
        .ok_or("id: the phone's id on the way by key, 64 hex digits")?;
    let folder = store::folder();
    let ticket = folder.as_deref().and_then(here).map(|route| route.ticket());
    if let (Some(phone), Some(folder), true) = (phone, folder, ticket.is_some())
        && store::set_route(&folder, phone, id)
    {
        changed();
    }
    Ok(json!({ "ticket": ticket }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_caller_by_key_is_from_no_network() {
        let address = address_of(&[0xab; 32]);
        assert_eq!(address.to_string(), "100::abab:abab:abab:abab");
        assert!(!address.is_loopback());
        assert!(!super::super::on_own_network(address));
        assert_ne!(address, address_of(&[0xcd; 32]));
    }

    /// Settings hears of a change made elsewhere, and hears of it once: an open page is drawn
    /// again when a phone turned the way by key on or off.
    #[tokio::test]
    async fn settings_hears_of_a_change_made_elsewhere() {
        use futures::StreamExt;
        let mut changes = std::pin::pin!(shown_changes());
        let bell = shown_bell();
        let before = *bell.borrow();
        shown_changed();
        assert_eq!(*bell.borrow(), before.wrapping_add(1));
        let heard = tokio::time::timeout(Duration::from_secs(5), changes.next()).await;
        assert_eq!(heard, Ok(Some(())));
    }

    /// A phone hears a ticket while the way is on, also while it is only starting, and none from
    /// the moment it is turned off, also while its run has not ended yet.
    #[test]
    fn a_phone_is_told_what_was_chosen_and_not_what_runs() {
        let dir = tempfile::tempdir().expect("a folder");
        let folder = dir.path().join("remote");
        assert_eq!(here(&folder), None);
        store::set_route_enabled(&folder, true).expect("the choice is written");
        // On for the first time: where the relay is has not been said yet.
        assert_eq!(here(&folder), None);
        store::set_route_relay(&folder, "https://relay.example/");
        let id = *SecretKey::from_bytes(&store::route_key(&folder).expect("a key")).public().as_bytes();
        let ticket = here(&folder).map(|route| route.ticket());
        assert_eq!(ticket, Some(format!("{}@https://relay.example/", invite::hex(&id))));
        store::set_route_enabled(&folder, false).expect("the choice is written");
        assert_eq!(here(&folder), None);
    }

    /// The same lines the service puts together (route/service/src/worker.js, `signed`), and a
    /// signature it can check with the id alone.
    #[test]
    fn the_saying_is_what_the_service_checks() {
        let key = SecretKey::from_bytes(&[7u8; 32]);
        let id = key.public().to_string();
        let devices = vec!["aa".repeat(32), "bb".repeat(32)];
        let text = saying(&id, 1_800_000_000, &devices, Some(&("cc".repeat(32), 1_800_000_180)), false);
        assert_eq!(
            text,
            format!(
                "varp-route computer v1\n{id}\n1800000000\n{},{}\n{}\n1800000180\non",
                devices[0],
                devices[1],
                "cc".repeat(32)
            )
        );
        assert_eq!(
            saying(&id, 5, &[], None, true),
            format!("varp-route computer v1\n{id}\n5\n\n\n0\noff")
        );
        let signature = key.sign(text.as_bytes()).to_bytes();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key.public().as_bytes())
            .verify(text.as_bytes(), &signature)
            .expect("the id checks the signature");
    }

    #[test]
    fn only_a_whole_id_in_small_letters_is_taken() {
        for id in ["", "abc", &"AB".repeat(32), &"zz".repeat(32)] {
            assert!(register(&json!({ "id": id }), None).is_err(), "{id}");
        }
        // Off: no ticket, and nothing is kept.
        assert_eq!(register(&json!({ "id": "ab".repeat(32) }), None), Ok(json!({ "ticket": null })));
    }
}
