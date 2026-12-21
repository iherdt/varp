//! The phone's way in: Varp's own SSH server, scoped to the bridge, and
//! pairing a phone with this Mac by a code (protocol/PAIRING.md in the phone
//! app's repository). macOS Remote Login is not used.
//!
//! The server listens on every interface while the bridge runs. A phone that
//! was paired signs in with its key and gets the bridge, nothing else: no
//! shell, no files, no forwarding. Pairing is opened from Settings > Remote Control for
//! three minutes; a phone that shows the code's one-time secret is let in only
//! after the person, at the Mac, clicks the six digits the phone shows among
//! three that the Mac offers.

mod bonjour;
mod invite;
mod notice;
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
    /// The code and two others, in random order: the person clicks the one
    /// the phone shows, so a click without looking lets nobody in.
    pub choices: Vec<String>,
    /// Another phone asked with the same code while this one waited.
    pub contested: bool,
    answer: Option<oneshot::Sender<Answer>>,
}

/// What the person did with a waiting phone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Allow,
    Deny,
    /// Clicked a code the phone does not show.
    Mismatch,
}

/// A waiting phone as Settings > Remote Control shows it.
#[derive(Clone)]
pub struct Asking {
    pub name: String,
    pub choices: Vec<String>,
    pub contested: bool,
}

#[derive(Default)]
struct State {
    invite: Option<Invite>,
    request: Option<Request>,
    /// Sessions of paired phones, by key, so that removing a phone ends them.
    live: Vec<(String, russh::server::Handle)>,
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
    /// What to type on a phone on another network: this Mac's VPN addresses, each
    /// with its name when the VPN's DNS has one. Looked up after pairing opens.
    away: Vec<String>,
}

/// Wrong short codes before pairing closes: one in 200,000 to guess it.
const TYPED_TRIES: u8 = 5;

/// How long phones found on the network are refused after one was turned away.
const NEARBY_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

/// The bridge's runtime, where the server and its sessions live.
static RUNTIME: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What Settings > Remote Control shows.
pub struct Snapshot {
    pub invite: Option<Invite>,
    /// The six digits to type on the phone, while pairing is open.
    pub typed: Option<String>,
    /// This Mac's address on a VPN, to type with the six digits away from its Wi-Fi.
    pub away: Vec<String>,
    pub request: Option<Asking>,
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
        typed: state.invite.as_ref().and(state.typed.clone()),
        away: if state.invite.is_some() { state.away.clone() } else { Vec::new() },
        invite: state.invite.clone(),
        request: state
            .request
            .as_ref()
            .map(|request| Asking {
                name: request.name.clone(),
                choices: request.choices.clone(),
                contested: request.contested,
            }),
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
    answer_locked(&mut state, Answer::Deny);
    state.invite = Some(invite.clone());
    state.typed = invite::new_typed_code();
    state.typed_misses = 0;
    state.away = Vec::new();
    drop(state);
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

pub fn close_pairing() {
    let mut state = state();
    answer_locked(&mut state, Answer::Deny);
    state.invite = None;
}

/// The person turned the waiting phone away.
pub fn deny() {
    answer_locked(&mut state(), Answer::Deny);
}

/// The person clicked one of the offered codes: the phone is let in only if
/// it is the one the phone shows.
pub fn pick(choice: &str) {
    let mut state = state();
    let Some(request) = state.request.as_ref() else {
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
    // Called from Settings on the app's main thread too, which has no tokio
    // runtime: the sessions are ended on the bridge's.
    let Some(runtime) = tokio::runtime::Handle::try_current().ok().or_else(|| RUNTIME.get().cloned()) else {
        return Ok(());
    };
    for (_, handle) in ended {
        runtime.spawn(async move {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "removed".into(), "en".into())
                .await;
        });
    }
    Ok(())
}

/// Starts the server on the bridge's runtime; it ends with the runtime.
pub(super) fn start(
    runtime: &tokio::runtime::Handle,
    bridge_socket: PathBuf,
    spawner: super::BridgeSpawner,
) {
    notice::set(spawner);
    let _ = RUNTIME.set(runtime.clone());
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
    // A phone with the code the Mac shows, or one that found the Mac on the
    // network: that one needs no code, the six digits alone decide.
    // A phone where the short code was typed is checked like one with the
    // whole code, and both derive the secret from the digits.
    let (token, name, nearby, typed) = if let Some((token, name)) = invite::parse_pair_command(command) {
        (token, name, false, None)
    } else if let Some(name) = invite::parse_nearby_command(command) {
        (invite::NEARBY, name, true, None)
    } else if let Some((digits, name)) = invite::parse_code_command(command) {
        (invite::typed_token(&digits), name, false, Some(digits))
    } else {
        return fail("request");
    };
    let (receiver, expires) = {
        let mut state = state();
        let expires = if nearby {
            if state
                .nearby_refused
                .is_some_and(|at| at.elapsed() < NEARBY_PAUSE)
            {
                return fail("denied");
            }
            SystemTime::now() + invite::LIFETIME
        } else {
            let Some(invite) = state.invite.as_ref() else {
                return fail("closed");
            };
            if invite.is_expired(SystemTime::now()) {
                return fail("expired");
            }
            let expires = invite.expires;
            if let Some(digits) = &typed {
                let right = state.typed.as_deref().is_some_and(|code| same(code.as_bytes(), digits.as_bytes()));
                if !right {
                    state.typed_misses += 1;
                    log::info!("pairing: a wrong short code was typed ({} of {TYPED_TRIES})", state.typed_misses);
                    if state.typed_misses >= TYPED_TRIES {
                        answer_locked(&mut state, Answer::Deny);
                        state.invite = None;
                        return fail("closed");
                    }
                    return fail("code");
                }
            } else if !same(&token, &invite.token) {
                return fail("token");
            }
            expires
        };
        if let Some(request) = state.request.as_mut() {
            // Someone else has the code too: the person is warned.
            request.contested = true;
            return fail("busy");
        }
        let (sender, receiver) = oneshot::channel();
        let code = invite::code(&host_blob, &phone_blob, &token);
        state.request = Some(Request {
            name: name.clone(),
            choices: choices(&code, random_u32),
            code,
            contested: false,
            answer: Some(sender),
        });
        (receiver, expires)
    };
    log::info!("pairing: \u{201c}{name}\u{201d} showed the code and waits");
    notice::tell(notice::Notice::Asking(name.clone()));
    // The person gets the rest of the code's three minutes and one more.
    let wait = expires
        .duration_since(SystemTime::now())
        .unwrap_or_default()
        + std::time::Duration::from_secs(60);
    let answer = match tokio::time::timeout(wait, receiver).await {
        Ok(Ok(answer)) => answer,
        _ => Answer::Deny,
    };
    {
        // Any answer ends pairing: the code is used up.
        let mut state = state();
        state.request = None;
        if !nearby {
            state.invite = None;
        } else if answer != Answer::Allow {
            state.nearby_refused = Some(std::time::Instant::now());
        }
    }
    log::info!("pairing: the person answered {answer:?}");
    match answer {
        Answer::Allow => {}
        Answer::Deny => return fail("denied"),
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
            serde_json::json!({ "ok": true, "mac": mac_name() }).to_string()
        }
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
pub(crate) fn mac_name() -> String {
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
    let mut addresses: Vec<String> = interface_addresses().into_iter().map(|(_, ip)| ip).collect();
    addresses.dedup();
    addresses.truncate(7);
    if let Some(name) = scutil("LocalHostName") {
        addresses.push(format!("{name}.local"));
    }
    addresses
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
    address.sin_addr = libc::in_addr { s_addr: u32::from(ip).to_be() };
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
                let rank = if name.starts_with("en") { 0 } else if name.starts_with("utun") { 1 } else { 2 };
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
    fn a_decoy_never_repeats_the_code() {
        let mut next = [42_917u32, 42_917, 1, 2, 1].into_iter();
        let choices = choices("042 917", || next.next().unwrap_or(3));
        assert_eq!(choices.iter().filter(|c| *c == "042 917").count(), 1);
        assert_eq!(choices[1], "042 917");
    }
}
