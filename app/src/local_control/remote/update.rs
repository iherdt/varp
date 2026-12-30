//! Fork (Varp): "a new version is available". Once a day (the first time a minute after
//! launch), and when the person asks in Settings > About, Varp reads a small file at
//! getvarp.app that names the newest version and where to download it. The file is signed
//! with a key whose public half is below; a file with a signature that does not check is
//! ignored, so that only a release made with that key can point people at a download.
//! Nothing is downloaded or installed: About shows the version and a button that opens the
//! download, and a notification says it once per version. Settings > About turns the daily
//! look off (`general.check_for_new_versions`).

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use serde::Deserialize;
use tokio::sync::Notify;
use warp_core::channel::ChannelState;
use warpui::SingletonEntity as _;
use warpui::notification::UserNotification;

use super::BridgeSpawner;
use crate::settings::{UpdatesEvery, VarpUpdateSettings};
use crate::workspace::Workspace;

/// The newest version, and its signature (Ed25519 over the file's exact bytes, base64) in
/// the same place with `.sig` added.
const MANIFEST: &str = "https://getvarp.app/updates/mac.json";
/// The public half of the key that signs it (raw Ed25519, base64). The private half is kept
/// by the release script's user, never in the repository.
const PUBLIC_KEY: &str = "p+BXUwGFYbZwCzhGSR9dXzM6nVpucwJzGTaN/SdYg24=";
/// Where a download may point: the project's releases on GitHub. The repository was
/// called varp-macos until 1.0.2, and Varp 1.0.1 and 1.0.2 accept only that address, so
/// the release keeps writing it (GitHub forwards it).
const DOWNLOADS: [&str; 2] = [
    "https://github.com/iherdt/varp/releases/",
    "https://github.com/iherdt/varp-macos/releases/",
];
const FIRST_AFTER: Duration = Duration::from_secs(60);
const ANSWERS_WITHIN: Duration = Duration::from_secs(20);
/// The file is a few hundred bytes; anything much bigger is not it.
const MOST_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Available {
    pub version: String,
    /// The download (a page or the disk image on GitHub).
    pub url: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    NotChecked,
    Checking,
    UpToDate(SystemTime),
    Available(Available),
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::NotChecked);
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// What Settings > About shows.
pub fn status() -> Status {
    STATUS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Looks now (Settings > About, "Check Now"), also when the daily look is off.
pub fn check_now() {
    set(Status::Checking);
    WAKE.notify_one();
}

fn set(status: Status) {
    *STATUS.lock().unwrap_or_else(PoisonError::into_inner) = status;
}

pub(super) fn start(runtime: &tokio::runtime::Handle, spawner: BridgeSpawner) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if ChannelState::has_warp_server() || own_version().is_none() || STARTED.set(()).is_err() {
        return;
    }
    runtime.spawn(run(spawner));
}

async fn run(spawner: BridgeSpawner) {
    let mut wait = FIRST_AFTER;
    loop {
        let asked = tokio::time::timeout(wait, WAKE.notified()).await.is_ok();
        // What the person chose, and Sparkle told of it where it is there (it starts with this).
        let chosen = spawner
            .spawn(|_, ctx| {
                let settings = VarpUpdateSettings::as_ref(ctx);
                let on = *settings.check_for_new_versions;
                let every = *settings.check_for_new_versions_every;
                #[cfg(target_os = "macos")]
                let installs = {
                    super::sparkle::apply(on.then_some(every), *settings.install_new_versions);
                    super::sparkle::is_there()
                };
                #[cfg(not(target_os = "macos"))]
                let installs = false;
                (on, every, installs)
            })
            .await;
        let (on, every, installs) = chosen.unwrap_or((false, UpdatesEvery::Day, false));
        wait = Duration::from_secs(every.seconds());
        if !on && !asked {
            continue;
        }
        set(Status::Checking);
        match look().await {
            Ok(Some(available)) => {
                set(Status::Available(available.clone()));
                if !asked && told_before(&available.version) {
                    continue;
                }
                // (Where Sparkle is, it shows the new version in a window of its own.)
                if !asked && !installs {
                    tell(&spawner, available).await;
                }
            }
            Ok(None) => set(Status::UpToDate(SystemTime::now())),
            Err(error) => {
                log::info!("new version check: {error}");
                set(Status::Failed(error));
            }
        }
    }
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    url: String,
}

async fn look() -> Result<Option<Available>, String> {
    static CLIENT: OnceLock<http_client::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(http_client::Client::new_external);
    let fetch = |url: String| async move {
        let response = client
            .get(url)
            .timeout(ANSWERS_WITHIN)
            .send()
            .await
            .map_err(|_| "getvarp.app could not be reached".to_owned())?;
        if !response.status().is_success() {
            return Err(format!(
                "getvarp.app answered {}",
                response.status().as_u16()
            ));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| "the answer broke off".to_owned())?;
        if bytes.len() > MOST_BYTES {
            return Err("the answer was too long".to_owned());
        }
        Ok(bytes.to_vec())
    };
    let file = fetch(MANIFEST.to_owned()).await?;
    let signature = fetch(format!("{MANIFEST}.sig")).await?;
    let found = checked(&file, &signature)?;
    let own = own_version().ok_or("this app has no version")?;
    Ok(newer(&found.version, &own).then_some(found))
}

/// The file, if its signature checks and what it says is sound.
fn checked(file: &[u8], signature: &[u8]) -> Result<Available, String> {
    let engine = base64::engine::general_purpose::STANDARD;
    let key = engine.decode(PUBLIC_KEY).map_err(|_| "no key".to_owned())?;
    let signature = engine
        .decode(String::from_utf8_lossy(signature).trim())
        .map_err(|_| "the signature is not base64".to_owned())?;
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, key)
        .verify(file, &signature)
        .map_err(|_| "the signature does not check: ignored".to_owned())?;
    let manifest: Manifest =
        serde_json::from_slice(file).map_err(|_| "the file is not understood".to_owned())?;
    if parts(&manifest.version).is_none() {
        return Err("the version is not understood".to_owned());
    }
    if !DOWNLOADS
        .iter()
        .any(|downloads| manifest.url.starts_with(downloads))
    {
        return Err("the download is not on the project's releases".to_owned());
    }
    Ok(Available {
        version: manifest.version,
        url: manifest.url,
    })
}

fn parts(version: &str) -> Option<Vec<u64>> {
    let parts = version
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    (!parts.is_empty() && parts.len() <= 4).then_some(parts)
}

/// `found` is a later version than `own` (1.0.10 after 1.0.9).
fn newer(found: &str, own: &str) -> bool {
    match (parts(found), parts(own)) {
        (Some(found), Some(own)) => found > own,
        _ => false,
    }
}

/// The version in the app bundle's Info.plist, when the app runs from a bundle.
pub fn own_version() -> Option<String> {
    static OWN: OnceLock<Option<String>> = OnceLock::new();
    OWN.get_or_init(|| {
        let exe = std::env::current_exe().ok()?;
        let info = exe.parent()?.parent()?.join("Info.plist");
        let value: plist::Value = plist::from_file(info).ok()?;
        let version = value
            .as_dictionary()?
            .get("CFBundleShortVersionString")?
            .as_string()?;
        (!version.is_empty()).then(|| version.to_owned())
    })
    .clone()
}

fn told_file() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".varp").join("update-told"))
}

/// The notification for this version was shown already; notes it otherwise.
fn told_before(version: &str) -> bool {
    let Some(file) = told_file() else {
        return true;
    };
    if std::fs::read_to_string(&file).is_ok_and(|told| told.trim() == version) {
        return true;
    }
    let _ = std::fs::write(&file, version);
    false
}

async fn tell(spawner: &BridgeSpawner, available: Available) {
    let _ = spawner
        .spawn(move |_, ctx| {
            let front = ctx.windows().frontmost_window_id();
            let mut window_ids = ctx.window_ids().collect::<Vec<_>>();
            window_ids.sort_by_key(|window_id| Some(*window_id) != front);
            let Some(workspace) = window_ids.into_iter().find_map(|window_id| {
                ctx.views_of_type::<Workspace>(window_id)
                    .and_then(|workspaces| workspaces.into_iter().next())
            }) else {
                return;
            };
            workspace.update(ctx, |_, ctx| {
                ctx.send_desktop_notification(
                    UserNotification::new(
                        format!("Varp {} is available", available.version),
                        "Download it from Settings \u{203a} About. Varp does not install it by itself.".to_owned(),
                        None,
                    ),
                    |_, error, _| log::info!("new version notice not shown: {error:?}"),
                );
            });
        })
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number() {
        assert!(newer("1.0.1", "1.0.0"));
        assert!(newer("1.0.10", "1.0.9"));
        assert!(newer("2.0", "1.9.9"));
        assert!(!newer("1.0.0", "1.0.0"));
        assert!(!newer("0.9.9", "1.0.0"));
        assert!(!newer("1.0.x", "1.0.0"));
    }

    #[test]
    fn a_file_without_the_right_signature_is_ignored() {
        let file = br#"{"version":"9.0.0","url":"https://github.com/iherdt/varp-macos/releases/tag/v9.0.0"}"#;
        let zeros = base64::engine::general_purpose::STANDARD.encode([0u8; 64]);
        assert!(checked(file, zeros.as_bytes()).is_err());
        assert!(checked(file, b"not base64 !").is_err());
    }

    /// A file signed with the real key (by the release script) passes. Run by hand:
    /// VARP_UPDATE_FILE=… VARP_UPDATE_SIG=… cargo test … -- --ignored signed_by_the_release
    #[test]
    #[ignore]
    fn a_file_signed_by_the_release_script_passes() {
        let file = std::fs::read(std::env::var("VARP_UPDATE_FILE").expect("VARP_UPDATE_FILE"))
            .expect("file");
        let sig =
            std::fs::read(std::env::var("VARP_UPDATE_SIG").expect("VARP_UPDATE_SIG")).expect("sig");
        let found = checked(&file, &sig).expect("checks");
        assert!(!found.version.is_empty());
        let mut changed = file.clone();
        changed[2] ^= 1;
        assert!(checked(&changed, &sig).is_err());
    }
}
