//! Fork (Varp): a new version installed with a click. Sparkle (sparkle-project.org, MIT) does
//! it: it reads a feed at getvarp.app that names the newest version and its disk image, checks
//! the image against the key in the app (the same one as `update`'s), shows what is new, and
//! on a click swaps the app and starts it again. It asks every time, or, where the person
//! chose that, installs when Varp is quit; it never restarts Varp by itself.
//!
//! The framework is in the app bundle when the build put it there (script/personal/build), and
//! it wants macOS 12. Without it, About offers the download as before. It is loaded when the
//! app has started, not linked: a build without it runs all the same.
//!
//! All of this is for the app's own thread.

use std::cell::RefCell;

use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::{MainThreadMarker, msg_send};
use objc2_foundation::{NSBundle, NSProcessInfo, NSString};

use crate::settings::{InstallUpdates, UpdatesEvery};

thread_local! {
    /// Sparkle's controller, once it runs. `Some(None)`: there is none here.
    static CONTROLLER: RefCell<Option<Option<Retained<AnyObject>>>> = const { RefCell::new(None) };
}

fn load() -> Option<Retained<AnyObject>> {
    MainThreadMarker::new()?;
    if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        < 12
    {
        return None;
    }
    let app = NSBundle::mainBundle();
    // Without a feed in the app's Info.plist Sparkle has nothing to ask, and says so in a window.
    app.objectForInfoDictionaryKey(&NSString::from_str("SUFeedURL"))?;
    let frameworks = app.privateFrameworksPath()?;
    let path = NSString::from_str(&format!("{frameworks}/Sparkle.framework"));
    let framework = NSBundle::bundleWithPath(&path)?;
    // (Code of the app's own bundle, signed with it.)
    if !unsafe { framework.load() } {
        log::warn!("Sparkle is in the app and could not be loaded");
        return None;
    }
    let class = AnyClass::get(c"SPUStandardUpdaterController")?;
    let none: Option<&AnyObject> = None;
    let controller: Option<Retained<AnyObject>> = unsafe {
        let made: Allocated<AnyObject> = msg_send![class, alloc];
        msg_send![made, initWithStartingUpdater: true, updaterDelegate: none, userDriverDelegate: none]
    };
    log::info!(
        "Sparkle: {}",
        if controller.is_some() {
            "started"
        } else {
            "did not start"
        }
    );
    controller
}

fn with<T>(run: impl FnOnce(&AnyObject, &AnyObject) -> T) -> Option<T> {
    CONTROLLER.with_borrow_mut(|known| {
        let controller = known.get_or_insert_with(load).as_ref()?;
        let updater: Option<Retained<AnyObject>> = unsafe { msg_send![&**controller, updater] };
        Some(run(controller, &*updater?))
    })
}

/// Whether Sparkle installs new versions here.
pub fn is_there() -> bool {
    with(|_, _| ()).is_some()
}

/// What the person chose in Settings > About: how often it looks, and whether a new version
/// waits for a click or is installed when Varp is quit. Sparkle keeps this itself, and is
/// only told what is different.
pub fn apply(every: Option<UpdatesEvery>, install: InstallUpdates) {
    with(|_, updater| unsafe {
        let looks: bool = msg_send![updater, automaticallyChecksForUpdates];
        if looks != every.is_some() {
            let _: () = msg_send![updater, setAutomaticallyChecksForUpdates: every.is_some()];
        }
        if let Some(every) = every {
            let seconds = every.seconds() as f64;
            let now: f64 = msg_send![updater, updateCheckInterval];
            if (now - seconds).abs() > 1. {
                let _: () = msg_send![updater, setUpdateCheckInterval: seconds];
            }
        }
        let on_quit = every.is_some() && install == InstallUpdates::OnQuit;
        let loads: bool = msg_send![updater, automaticallyDownloadsUpdates];
        if loads != on_quit {
            let _: () = msg_send![updater, setAutomaticallyDownloadsUpdates: on_quit];
        }
    });
}

/// Looks now, in Sparkle's own window: it says that Varp is up to date, or shows the new
/// version with what is new in it and "Install Update".
pub fn check_now() {
    with(|controller, updater| unsafe {
        let can: bool = msg_send![updater, canCheckForUpdates];
        if can {
            let none: Option<&AnyObject> = None;
            let _: () = msg_send![controller, checkForUpdates: none];
        }
    });
}
