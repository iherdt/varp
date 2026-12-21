//! The phones that asked this Mac for notifications, and what each wants.
//!
//! A phone registers itself over the bridge (`push.register`): the address
//! under which the relay reaches it, the key its messages are sealed with,
//! and what it wants to hear about. That is kept in
//! `~/.varp/push/devices.json`, for the owner only, so that it holds across a
//! restart of the app. The phone is the one that knows what is right: it
//! sends everything again when something changes.

use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// More phones than this do not register with one Mac.
const MOST: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Want {
    pub ask: bool,
    pub done: bool,
    /// The shortest time of work, in seconds, after which a finished agent
    /// is worth a notification.
    pub done_after: u64,
}

/// How the last notification to a phone went.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Last {
    pub at: u64,
    pub kind: String,
    pub ok: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Device {
    /// The id the phone made for itself.
    pub device: String,
    pub name: String,
    /// What the phone calls this Mac.
    pub machine: String,
    pub relay: String,
    pub address: String,
    pub expires: u64,
    /// 32 bytes in base64.
    pub key: String,
    pub want: Want,
    pub muted: Vec<String>,
    #[serde(default)]
    pub last: Option<Last>,
    /// The key of the paired phone that registered it (its SSH key, as phones.json has
    /// it): removing that phone removes this. None for registrations made before 1.0 or
    /// through the socket on this Mac.
    #[serde(default)]
    pub phone: Option<String>,
}

impl Device {
    pub(super) fn key(&self) -> Option<Vec<u8>> {
        base64::engine::general_purpose::STANDARD
            .decode(&self.key)
            .ok()
            .filter(|key| key.len() == 32)
    }

    /// What `push.register` was given. The message says what is wrong.
    pub(super) fn from_args(args: &Value) -> Result<Self, String> {
        let text = |key: &str, longest: usize| {
            args[key]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty() && text.chars().count() <= longest)
                .map(str::to_owned)
        };
        let device = text("device", 64)
            .filter(|device| is_id(device))
            .ok_or("device: the phone's id, letters, digits and - only")?;
        let relay = text("relay", 200)
            .filter(|relay| is_relay(relay))
            .ok_or("relay: an https address")?;
        let address = text("address", 1300).ok_or("address: what the relay gave the phone")?;
        let expires = args["expires"].as_u64().ok_or("expires: a time")?;
        let key = text("key", 64).ok_or("key: 32 bytes in base64")?;
        let want = &args["want"];
        let found = Self {
            device,
            name: text("name", 80).unwrap_or_default(),
            machine: text("machine", 80).unwrap_or_default(),
            relay: relay.trim_end_matches('/').to_owned(),
            address,
            expires,
            key,
            want: Want {
                ask: want["ask"].as_bool().unwrap_or(true),
                done: want["done"].as_bool().unwrap_or(true),
                done_after: want["done_after"].as_u64().unwrap_or(60).min(86400),
            },
            muted: args["muted"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| !name.is_empty() && name.len() <= 200)
                .take(500)
                .map(str::to_owned)
                .collect(),
            last: None,
            phone: None,
        };
        found.key().ok_or("key: 32 bytes in base64")?;
        Ok(found)
    }

    /// For `push.get`: without the key and the address.
    pub(super) fn shown(&self) -> Value {
        serde_json::json!({
            "registered": true,
            "want": self.want,
            "muted": self.muted,
            "expires": self.expires,
            "last": self.last,
        })
    }
}

pub(super) fn is_id(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= 64
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// A relay a phone may name: `https://` and a host name (no address, no `localhost`, no
/// `.local`), with no user, query or fragment and at most a path. So a phone cannot have
/// this Mac post to a service on itself or on its network by address. A relay on this
/// Mac itself, over plain http, is taken only in tests or with `VARP_LOCAL_RELAY=1` set.
pub(super) fn is_relay(relay: &str) -> bool {
    let Ok(url) = url::Url::parse(relay) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return false;
    }
    let local = cfg!(test) || std::env::var_os("VARP_LOCAL_RELAY").is_some_and(|value| value == "1");
    match (url.scheme(), url.host()) {
        ("https", Some(url::Host::Domain(host))) => {
            let host = host.to_ascii_lowercase();
            host.contains('.')
                && host != "localhost"
                && !host.ends_with(".localhost")
                && !host.ends_with(".local")
                && !host.ends_with('.')
        }
        ("http", Some(url::Host::Ipv4(ip))) => local && ip.is_loopback() && url.port().is_some(),
        ("http", Some(url::Host::Domain("localhost"))) => local && url.port().is_some(),
        _ => false,
    }
}

fn file() -> PathBuf {
    let folder = ::local_control::discovery_dir();
    folder
        .parent()
        .map(ToOwned::to_owned)
        .unwrap_or(folder)
        .join("push")
        .join("devices.json")
}

/// The phones, read from the file the first time they are asked for.
static DEVICES: Mutex<Option<Vec<Device>>> = Mutex::new(None);

fn known() -> MutexGuard<'static, Option<Vec<Device>>> {
    let mut devices = DEVICES.lock().unwrap_or_else(PoisonError::into_inner);
    if devices.is_none() {
        let read = std::fs::read(file())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Vec<Device>>(&bytes).ok());
        *devices = Some(read.unwrap_or_default());
    }
    devices
}

fn keep(devices: &[Device]) {
    let path = file();
    let Some(folder) = path.parent() else {
        return;
    };
    let written = (|| {
        std::fs::create_dir_all(folder)?;
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))?;
        let new = path.with_extension("json.new");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let file = options.open(&new)?;
        serde_json::to_writer_pretty(file, devices).map_err(std::io::Error::other)?;
        std::fs::rename(&new, &path)
    })();
    if let Err(error) = written {
        log::warn!("the phones for notifications were not kept: {error}");
    }
}

/// The registrations still in force: one past its `expires` is forgotten.
fn current() -> MutexGuard<'static, Option<Vec<Device>>> {
    let mut devices = known();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    if let Some(list) = devices.as_mut() {
        let before = list.len();
        list.retain(|device| device.expires > now);
        if list.len() != before {
            log::info!("{} expired registration(s) for notifications forgotten", before - list.len());
            keep(list);
        }
    }
    devices
}

pub(super) fn all() -> Vec<Device> {
    current().clone().unwrap_or_default()
}

pub(super) fn any() -> bool {
    current().as_ref().is_some_and(|devices| !devices.is_empty())
}

pub(super) fn get(device: &str) -> Option<Device> {
    current()
        .as_ref()?
        .iter()
        .find(|known| known.device == device)
        .cloned()
}

/// Takes a phone in, in place of what was known of it. `false` when there are
/// too many.
pub(super) fn put(mut device: Device) -> bool {
    let mut known = known();
    let devices = known.get_or_insert_with(Vec::new);
    let at = devices
        .iter()
        .position(|known| known.device == device.device);
    match at {
        Some(at) => {
            device.last = devices[at].last.take();
            devices[at] = device;
        }
        None if devices.len() < MOST => devices.push(device),
        None => return false,
    }
    keep(devices);
    true
}

/// Forgets the phones for notifications that the paired phone with this key registered,
/// and, when no phone is paired any more, those whose phone is not known. Their ids.
pub(super) fn forget_phone(phone: &str, none_left: bool) -> Vec<String> {
    let mut known = known();
    let devices = known.get_or_insert_with(Vec::new);
    let mut gone = Vec::new();
    devices.retain(|device| {
        let goes = match &device.phone {
            Some(owner) => owner == phone,
            None => none_left,
        };
        if goes {
            gone.push(device.device.clone());
        }
        !goes
    });
    if !gone.is_empty() {
        keep(devices);
    }
    gone
}

pub(super) fn remove(device: &str) -> bool {
    let mut known = known();
    let devices = known.get_or_insert_with(Vec::new);
    let before = devices.len();
    devices.retain(|known| known.device != device);
    let removed = devices.len() != before;
    if removed {
        keep(devices);
    }
    removed
}

/// Notes how a notification went.
pub(super) fn told(device: &str, last: Last) {
    let mut known = known();
    let devices = known.get_or_insert_with(Vec::new);
    if let Some(known) = devices.iter_mut().find(|known| known.device == device) {
        known.last = Some(last);
        keep(devices);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn args() -> Value {
        json!({
            "device": "0B5C-11", "name": " My iPhone ", "machine": "M-1",
            "relay": "https://push.example/", "address": "v1.abc", "expires": 4_000_000_000_000u64,
            "key": base64::engine::general_purpose::STANDARD.encode([7u8; 32]),
            "want": {"ask": true, "done": false, "done_after": 300},
            "muted": ["scratch", "", 7],
        })
    }

    #[test]
    fn a_phone_registers_with_what_it_wants() {
        let device = Device::from_args(&args()).expect("a phone");
        assert_eq!(device.name, "My iPhone");
        assert_eq!(device.relay, "https://push.example");
        assert_eq!(
            device.want,
            Want {
                ask: true,
                done: false,
                done_after: 300
            }
        );
        assert_eq!(device.muted, vec!["scratch".to_owned()]);
        assert_eq!(device.key(), Some(vec![7u8; 32]));
        let shown = device.shown();
        assert_eq!(shown["registered"], true);
        assert!(shown.get("key").is_none() && shown.get("address").is_none());
        // Without a word about what it wants, it wants both, after a minute.
        let mut plain = args();
        plain.as_object_mut().expect("an object").remove("want");
        let device = Device::from_args(&plain).expect("a phone");
        assert_eq!(
            device.want,
            Want {
                ask: true,
                done: true,
                done_after: 60
            }
        );
    }

    #[test]
    fn what_is_not_right_is_not_taken() {
        let with = |key: &str, value: Value| {
            let mut args = args();
            args[key] = value;
            Device::from_args(&args).err()
        };
        assert!(with("device", json!("a/b")).is_some());
        assert!(with("device", json!("")).is_some());
        assert!(with("relay", json!("http://push.example")).is_some());
        assert!(with("relay", json!("https://user@push.example")).is_some());
        assert!(with("relay", json!("file:///etc")).is_some());
        assert!(with("relay", json!("http://127.0.0.1:18941")).is_none());
        assert!(with("relay", json!("https://push.getvarp.app")).is_none());
        assert!(with("relay", json!("https://10.0.0.1")).is_some());
        assert!(with("relay", json!("https://[::1]:443")).is_some());
        assert!(with("relay", json!("https://localhost")).is_some());
        assert!(with("relay", json!("https://printer.local")).is_some());
        assert!(with("relay", json!("https://intranet")).is_some());
        assert!(with("relay", json!("https://push.example?x=1")).is_some());
        assert!(with("key", json!("c2hvcnQ=")).is_some());
        assert!(with("address", json!("")).is_some());
        assert!(with("expires", json!("soon")).is_some());
    }
}
