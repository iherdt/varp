//! What the phone server keeps in `~/.varp/remote/`: its host key and the
//! phones that were paired with this Mac. Both files are the owner's only.

use std::collections::HashSet;
use std::fs::Permissions;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use russh::keys::ssh_key::LineEnding;
use russh::keys::ssh_key::private::Ed25519Keypair;
use russh::keys::{PrivateKey, PublicKey};
use serde::{Deserialize, Serialize};

/// A paired phone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Phone {
    /// Its public key, OpenSSH form without a comment.
    pub key: String,
    pub name: String,
    /// Unix seconds.
    pub paired: u64,
    pub seen: u64,
    /// Its id on the way by key (route.rs), once it said one: who is let in there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
}

pub fn folder() -> Option<PathBuf> {
    // Never the home folder of whoever runs the tests: what is chosen there would decide what
    // they see.
    #[cfg(test)]
    return TEST_FOLDER.get().cloned();
    #[cfg(not(test))]
    Some(dirs::home_dir()?.join(".varp").join("remote"))
}

/// Tests keep their host key and phones here; without it they have no folder at all.
#[cfg(test)]
pub static TEST_FOLDER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn ensure(folder: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(folder)?;
    std::fs::set_permissions(folder, Permissions::from_mode(0o700))
}

/// Every change of phones.json goes through this lock, so that two changes at once (a phone
/// connecting while it is removed in Settings) cannot undo each other.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The keys of the paired phones, as phones.json last said: asked on every sign-in and
/// every new channel, so it is kept in memory and dropped whenever the file is written.
static KEYS: Mutex<Option<(PathBuf, HashSet<String>)>> = Mutex::new(None);

/// Whether the key is a paired phone's, now.
pub fn is_paired(folder: &Path, key: &str) -> bool {
    let mut cache = KEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if cache.as_ref().is_none_or(|(cached, _)| cached != folder) {
        let keys = phones(folder).into_iter().map(|phone| phone.key).collect();
        *cache = Some((folder.to_path_buf(), keys));
    }
    cache.as_ref().is_some_and(|(_, keys)| keys.contains(key))
}

fn forget_keys() {
    *KEYS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Writes a new file of its own next to the target (mode 600 from the start, a name no one
/// can guess), flushes it to disk and renames it over the target.
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut suffix = [0u8; 8];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut suffix);
    let suffix: String = suffix.iter().map(|byte| format!("{byte:02x}")).collect();
    let staged = path.with_extension(format!("new-{suffix}"));
    let result = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&staged, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    forget_keys();
    result
}

/// The host key, made on first use.
pub fn host_key(folder: &Path) -> Result<PrivateKey, String> {
    let path = folder.join("host_key");
    match std::fs::read_to_string(&path) {
        Ok(text) => return PrivateKey::from_openssh(text).map_err(|err| format!("read host key: {err}")),
        // Only a missing key is made anew: any other error would change the key the
        // paired phones know this Mac by.
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            return Err(format!("read host key: {error}"));
        }
        Err(_) => {}
    }
    ensure(folder).map_err(|err| format!("create {}: {err}", folder.display()))?;
    let mut seed = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut seed)
        .map_err(|_| "make host key: no randomness".to_owned())?;
    let key = PrivateKey::from(Ed25519Keypair::from_seed(&seed));
    let text = key
        .to_openssh(LineEnding::LF)
        .map_err(|err| format!("write host key: {err}"))?;
    write(&path, text.as_bytes()).map_err(|err| format!("write {}: {err}", path.display()))?;
    Ok(key)
}

/// Whether phones may connect: the person's choice in Settings > Remote Control. Before it
/// was made: on when a phone is paired (a Mac that had phones before 1.0 keeps working),
/// otherwise off.
pub fn enabled(folder: &Path) -> bool {
    match std::fs::read_to_string(folder.join("enabled")) {
        Ok(text) => text.trim() == "on",
        Err(_) => !phones(folder).is_empty(),
    }
}

pub fn set_enabled(folder: &Path, on: bool) -> Result<(), String> {
    ensure(folder).map_err(|err| format!("create {}: {err}", folder.display()))?;
    let path = folder.join("enabled");
    write(&path, if on { b"on\n" } else { b"off\n" }).map_err(|err| format!("write {}: {err}", path.display()))
}

/// Whether this Mac also takes its phones by its key, without a VPN (route.rs): off until
/// the person turns it on in Settings > Remote Control.
pub fn route_enabled(folder: &Path) -> bool {
    std::fs::read_to_string(folder.join("route")).is_ok_and(|text| text.trim() == "on")
}

pub fn set_route_enabled(folder: &Path, on: bool) -> Result<(), String> {
    ensure(folder).map_err(|err| format!("create {}: {err}", folder.display()))?;
    let path = folder.join("route");
    write(&path, if on { b"on\n" } else { b"off\n" }).map_err(|err| format!("write {}: {err}", path.display()))
}

/// Which phone turned the way by key on or off last, which of the two, and when. None when it was
/// done at this Mac.
pub fn route_by(folder: &Path) -> Option<(String, bool, u64)> {
    let text = std::fs::read_to_string(folder.join("route_by")).ok()?;
    let said: serde_json::Value = serde_json::from_str(&text).ok()?;
    Some((said["name"].as_str()?.to_owned(), said["on"].as_bool()?, said["at"].as_u64()?))
}

pub fn set_route_by(folder: &Path, by: Option<(&str, bool)>) {
    let path = folder.join("route_by");
    let _ = match by {
        Some((name, on)) => {
            let said = serde_json::json!({ "name": name, "on": on, "at": now() });
            write(&path, said.to_string().as_bytes())
        }
        None => std::fs::remove_file(&path),
    };
}

/// Whether the route service has not heard yet that the way by key was turned off: it did not
/// answer, or Varp was quit before. It is told at the next start (route.rs, `forget`).
pub fn route_off_untold(folder: &Path) -> bool {
    folder.join("route_off_untold").exists()
}

pub fn set_route_off_untold(folder: &Path, untold: bool) {
    let path = folder.join("route_off_untold");
    let _ = if untold { write(&path, b"") } else { std::fs::remove_file(&path) };
}

/// This Mac's key on the way by key, made on first use: 32 bytes, kept as hex, mode 600.
pub fn route_key(folder: &Path) -> Result<[u8; 32], String> {
    let path = folder.join("route_key");
    if let Ok(text) = std::fs::read_to_string(&path) {
        return super::invite::unhex::<32>(text.trim()).ok_or_else(|| format!("{} is not a key", path.display()));
    }
    ensure(folder).map_err(|err| format!("create {}: {err}", folder.display()))?;
    let mut key = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut key).map_err(|_| "no randomness".to_owned())?;
    write(&path, super::invite::hex(&key).as_bytes()).map_err(|err| format!("write {}: {err}", path.display()))?;
    Ok(key)
}

/// Where the relay is, as the route service last said it: used when the service does not answer.
pub fn route_relay(folder: &Path) -> Option<String> {
    let text = std::fs::read_to_string(folder.join("route_relay")).ok()?;
    Some(text.trim().to_owned()).filter(|relay| !relay.is_empty())
}

pub fn set_route_relay(folder: &Path, relay: &str) {
    if route_relay(folder).as_deref() != Some(relay) {
        let _ = write(&folder.join("route_relay"), relay.as_bytes());
    }
}

/// Notes a paired phone's id on the way by key. Whether that changed the list.
pub fn set_route(folder: &Path, key: &str, id: &str) -> bool {
    let _lock = lock();
    let mut all = phones(folder);
    let Some(phone) = all.iter_mut().find(|phone| phone.key == key) else {
        return false;
    };
    if phone.route.as_deref() == Some(id) {
        return false;
    }
    phone.route = Some(id.to_owned());
    save_phones(folder, &all).is_ok()
}

/// The ids of the paired phones on the way by key.
pub fn routes(folder: &Path) -> Vec<String> {
    let mut ids: Vec<String> = phones(folder).into_iter().filter_map(|phone| phone.route).collect();
    ids.sort();
    ids.dedup();
    ids
}

/// The key's public blob, as SSH sends it.
pub fn blob(key: &PublicKey) -> Vec<u8> {
    key.to_bytes().unwrap_or_default()
}

/// The OpenSSH line of a key, without its comment.
pub fn line(key: &PublicKey) -> String {
    let mut key = key.clone();
    key.set_comment("");
    key.to_openssh().unwrap_or_default().trim().to_owned()
}

pub fn phones(folder: &Path) -> Vec<Phone> {
    std::fs::read_to_string(folder.join("phones.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save_phones(folder: &Path, phones: &[Phone]) -> Result<(), String> {
    ensure(folder).map_err(|err| format!("create {}: {err}", folder.display()))?;
    let text = serde_json::to_string_pretty(phones).map_err(|err| err.to_string())?;
    let path = folder.join("phones.json");
    write(&path, text.as_bytes()).map_err(|err| format!("write {}: {err}", path.display()))
}

/// Adds the phone, or gives a phone that pairs again its new name and date.
pub fn add(folder: &Path, key: &str, name: &str) -> Result<(), String> {
    let _lock = lock();
    let mut all = phones(folder);
    let now = now();
    match all.iter_mut().find(|phone| phone.key == key) {
        Some(phone) => {
            phone.name = name.to_owned();
            phone.paired = now;
            phone.seen = now;
        }
        None => {
            let name = distinct_name(&all, name);
            all.push(Phone {
                key: key.to_owned(),
                name,
                paired: now,
                seen: now,
                route: None,
            })
        }
    }
    save_phones(folder, &all)
}

/// The name, or with a number when another paired phone has it ("iPhone 16 Pro 2"): each
/// pairing is a phone of its own, and the list tells them apart.
fn distinct_name(all: &[Phone], name: &str) -> String {
    let taken = |candidate: &str| all.iter().any(|phone| phone.name == candidate);
    if !taken(name) {
        return name.to_owned();
    }
    (2..)
        .map(|number| format!("{name} {number}"))
        .find(|candidate| !taken(candidate))
        .expect("a free number")
}

/// Gives a paired phone the name typed in Settings > Remote Control: trimmed, without
/// control characters, at most 40 characters.
pub fn rename(folder: &Path, key: &str, name: &str) -> Result<(), String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name: String = name.trim().chars().take(40).collect();
    let name = name.trim_end().to_owned();
    if name.is_empty() {
        return Err("the name is empty".to_owned());
    }
    let _lock = lock();
    let mut all = phones(folder);
    let phone = all.iter_mut().find(|phone| phone.key == key).ok_or("no such phone")?;
    phone.name = name;
    save_phones(folder, &all)
}

pub fn remove(folder: &Path, key: &str) -> Result<(), String> {
    let _lock = lock();
    let mut all = phones(folder);
    all.retain(|phone| phone.key != key);
    save_phones(folder, &all)
}

/// Notes that a phone connected; written at most once a minute per phone.
pub fn seen(folder: &Path, key: &str) {
    let _lock = lock();
    let mut all = phones(folder);
    let now = now();
    let Some(phone) = all.iter_mut().find(|phone| phone.key == key) else {
        return;
    };
    if now.saturating_sub(phone.seen) < 60 {
        return;
    }
    phone.seen = now;
    let _ = save_phones(folder, &all);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_host_key_stays_and_phones_come_and_go() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("remote");
        let first = host_key(&folder).unwrap();
        let again = host_key(&folder).unwrap();
        assert_eq!(first.public_key(), again.public_key());
        let mode = std::fs::metadata(folder.join("host_key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(line(first.public_key()).starts_with("ssh-ed25519 AAAA"));

        add(&folder, "ecdsa-sha2-nistp256 AAAA1", "Phone").unwrap();
        // The same name again, from another pairing: numbered.
        add(&folder, "ecdsa-sha2-nistp256 AAAA2", "Phone").unwrap();
        add(&folder, "ecdsa-sha2-nistp256 AAAA3", "Phone").unwrap();
        let names: Vec<_> = phones(&folder).iter().map(|phone| phone.name.clone()).collect();
        assert!(names.contains(&"Phone 2".to_owned()) && names.contains(&"Phone 3".to_owned()), "{names:?}");
        remove(&folder, "ecdsa-sha2-nistp256 AAAA2").unwrap();
        remove(&folder, "ecdsa-sha2-nistp256 AAAA3").unwrap();
        add(&folder, "ecdsa-sha2-nistp256 AAAA2", "Other").unwrap();
        add(&folder, "ecdsa-sha2-nistp256 AAAA1", "Renamed").unwrap();
        let all = phones(&folder);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Renamed");
        // Named by hand on the Mac.
        rename(&folder, "ecdsa-sha2-nistp256 AAAA1", "  Work\tphone \n").unwrap();
        assert_eq!(phones(&folder)[0].name, "Workphone");
        rename(&folder, "ecdsa-sha2-nistp256 AAAA1", "My  iPhone").unwrap();
        assert_eq!(phones(&folder)[0].name, "My  iPhone");
        assert!(rename(&folder, "ecdsa-sha2-nistp256 AAAA1", "   ").is_err());
        assert!(rename(&folder, "ecdsa-sha2-nistp256 NONE", "X").is_err());
        rename(&folder, "ecdsa-sha2-nistp256 AAAA1", &"x".repeat(60)).unwrap();
        assert_eq!(phones(&folder)[0].name.len(), 40);
        assert!(is_paired(&folder, "ecdsa-sha2-nistp256 AAAA1"));
        remove(&folder, "ecdsa-sha2-nistp256 AAAA1").unwrap();
        assert_eq!(phones(&folder).len(), 1);
        // The cache follows the file at once.
        assert!(!is_paired(&folder, "ecdsa-sha2-nistp256 AAAA1"));
        assert!(is_paired(&folder, "ecdsa-sha2-nistp256 AAAA2"));
        // A phone seen after it was removed does not come back.
        seen(&folder, "ecdsa-sha2-nistp256 AAAA1");
        assert!(!is_paired(&folder, "ecdsa-sha2-nistp256 AAAA1"));
        // No staged files are left behind.
        let left: Vec<_> = std::fs::read_dir(&folder).unwrap().filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.contains(".new")).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}
