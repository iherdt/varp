//! The phone's way in: Varp's own SSH server, scoped to the bridge, and
//! pairing a phone with this Mac by a code (protocol/PAIRING.md in the phone
//! app's repository). macOS Remote Login is not used.
//!
//! The server listens on every interface while the bridge runs. A phone that
//! was paired signs in with its key and gets the bridge, nothing else: no
//! shell, no files, no forwarding. Pairing is opened from Settings > Phone for
//! three minutes; a phone that shows the code's one-time secret is let in only
//! after the person allows it on the Mac, with the same six digits on both
//! screens.

mod invite;
mod server;
mod store;

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::SystemTime;

use tokio::sync::oneshot;

pub use invite::Invite;
pub use store::Phone;

/// The port phones connect to.
pub const PORT: u16 = 8278;

/// A phone that showed the code and waits for the person's answer.
pub struct Request {
    pub name: String,
    pub code: String,
    answer: Option<oneshot::Sender<bool>>,
}

#[derive(Default)]
struct State {
    invite: Option<Invite>,
    request: Option<Request>,
    /// Sessions of paired phones, by key, so that removing a phone ends them.
    live: Vec<(String, russh::server::Handle)>,
    /// Whether the server listens, or why not.
    listening: Option<Result<u16, String>>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What Settings > Phone shows.
pub struct Snapshot {
    pub invite: Option<Invite>,
    /// The phone's name and the code.
    pub request: Option<(String, String)>,
    pub listening: Option<Result<u16, String>>,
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
    Snapshot {
        invite: state.invite.clone(),
        request: state
            .request
            .as_ref()
            .map(|request| (request.name.clone(), request.code.clone())),
        listening: state.listening.clone(),
    }
}

/// Opens pairing for three minutes with a fresh code.
pub fn open_pairing() -> Result<Invite, String> {
    let folder = store::folder().ok_or("no home folder")?;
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
    };
    let mut state = state();
    answer_locked(&mut state, false);
    state.invite = Some(invite.clone());
    Ok(invite)
}

pub fn close_pairing() {
    let mut state = state();
    answer_locked(&mut state, false);
    state.invite = None;
}

/// The person's answer to the waiting phone.
pub fn answer(allow: bool) {
    answer_locked(&mut state(), allow);
}

fn answer_locked(state: &mut State, allow: bool) {
    if let Some(mut request) = state.request.take()
        && let Some(answer) = request.answer.take()
    {
        let _ = answer.send(allow);
    }
}

pub fn phones() -> Vec<Phone> {
    store::folder()
        .map(|folder| store::phones(&folder))
        .unwrap_or_default()
}

/// Forgets a phone and ends its sessions.
pub fn remove_phone(key: &str) -> Result<(), String> {
    let folder = store::folder().ok_or("no home folder")?;
    store::remove(&folder, key)?;
    let ended: Vec<_> = {
        let mut state = state();
        let (ended, kept) = std::mem::take(&mut state.live)
            .into_iter()
            .partition(|(live, _)| live == key);
        state.live = kept;
        ended
    };
    for (_, handle) in ended {
        tokio::spawn(async move {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "removed".into(), "en".into())
                .await;
        });
    }
    Ok(())
}

/// Starts the server on the bridge's runtime; it ends with the runtime.
pub fn start(runtime: &tokio::runtime::Handle, bridge_socket: PathBuf) {
    let Some(folder) = store::folder() else {
        state().listening = Some(Err("no home folder".into()));
        return;
    };
    match store::host_key(&folder) {
        Ok(key) => {
            runtime.spawn(server::run(key, folder, bridge_socket));
        }
        Err(error) => {
            log::warn!("phone server did not start: {error}");
            state().listening = Some(Err(error));
        }
    }
}

fn set_listening(result: Result<u16, String>) {
    state().listening = Some(result);
}

fn add_live(key: String, handle: russh::server::Handle) {
    let mut state = state();
    // Ended sessions stay listed until a phone is removed; the newest are kept.
    if state.live.len() >= 64 {
        state.live.remove(0);
    }
    state.live.push((key, handle));
}

/// Checks a pair request and waits for the person's answer. The answer line
/// for the phone.
async fn pair(command: &str, phone_key: String, phone_blob: Vec<u8>, host_blob: Vec<u8>) -> String {
    let fail = |error: &str| serde_json::json!({ "ok": false, "error": error }).to_string();
    let Some((token, name)) = invite::parse_pair_command(command) else {
        return fail("request");
    };
    let (receiver, expires) = {
        let mut state = state();
        let Some(invite) = state.invite.as_ref() else {
            return fail("closed");
        };
        if invite.is_expired(SystemTime::now()) {
            return fail("expired");
        }
        if !same(&token, &invite.token) {
            return fail("token");
        }
        if state.request.is_some() {
            return fail("busy");
        }
        let expires = invite.expires;
        let (sender, receiver) = oneshot::channel();
        state.request = Some(Request {
            name: name.clone(),
            code: invite::code(&host_blob, &phone_blob, &token),
            answer: Some(sender),
        });
        (receiver, expires)
    };
    // The person gets the rest of the code's three minutes and one more.
    let wait = expires
        .duration_since(SystemTime::now())
        .unwrap_or_default()
        + std::time::Duration::from_secs(60);
    let allowed = matches!(tokio::time::timeout(wait, receiver).await, Ok(Ok(true)));
    {
        // Any answer ends pairing: the code is used up.
        let mut state = state();
        state.request = None;
        state.invite = None;
    }
    if !allowed {
        return fail("denied");
    }
    let saved = store::folder()
        .ok_or_else(|| "no home folder".to_owned())
        .and_then(|folder| store::add(&folder, &phone_key, &name));
    match saved {
        Ok(()) => serde_json::json!({ "ok": true, "mac": mac_name() }).to_string(),
        Err(error) => {
            log::warn!("could not keep the paired phone: {error}");
            fail("save")
        }
    }
}

/// Equal in constant time.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The Mac's name as Sharing settings show it.
fn mac_name() -> String {
    scutil("ComputerName").unwrap_or_else(|| "Mac".to_owned())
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
fn addresses() -> Vec<String> {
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
                let rank = if name.starts_with("en") { 0 } else if name.starts_with("utun") { 1 } else { 2 };
                found.push((rank, ip.to_string()));
            }
            libc::freeifaddrs(list);
        }
    }
    found.sort();
    let mut addresses: Vec<String> = found.into_iter().map(|(_, ip)| ip).collect();
    addresses.dedup();
    addresses.truncate(7);
    if let Some(name) = scutil("LocalHostName") {
        addresses.push(format!("{name}.local"));
    }
    addresses
}
