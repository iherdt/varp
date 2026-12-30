//! Fork (Varp): an item in the menu bar, with a menu of the app's own kind.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{AnyThread, MainThreadMarker, class, msg_send};
use objc2_app_kit::{NSImage, NSMenu};
use objc2_foundation::{NSData, NSSize, NSString};
use warpui_core::platform::menu::Menu;

use super::menus::make_dock_menu;

/// What the item shows.
pub struct StatusItem {
    /// A picture of black and clear only, in twice the size of `size`: macOS colors it.
    pub image: &'static [u8],
    pub size: (f64, f64),
    /// Beside the picture. Empty: the picture alone.
    pub title: String,
    pub tooltip: String,
    pub menu: Menu,
}

thread_local! {
    static ITEM: RefCell<Option<Retained<AnyObject>>> = const { RefCell::new(None) };
}

/// Shows the item, changes it, or takes it away (`None`). On the app's main thread only; from
/// another one nothing happens.
pub fn set_status_item(shown: Option<StatusItem>) {
    if MainThreadMarker::new().is_none() {
        return;
    }
    ITEM.with_borrow_mut(|item| unsafe {
        let bar: Retained<AnyObject> = msg_send![class!(NSStatusBar), systemStatusBar];
        let Some(shown) = shown else {
            if let Some(old) = item.take() {
                let _: () = msg_send![&*bar, removeStatusItem: &*old];
            }
            return;
        };
        if item.is_none() {
            // (NSVariableStatusItemLength: as wide as what it shows.)
            let new: Retained<AnyObject> = msg_send![&*bar, statusItemWithLength: -1.0f64];
            let button: Option<Retained<AnyObject>> = msg_send![&*new, button];
            let data = NSData::with_bytes(shown.image);
            if let (Some(button), Some(image)) =
                (button, NSImage::initWithData(NSImage::alloc(), &data))
            {
                image.setSize(NSSize::new(shown.size.0, shown.size.1));
                image.setTemplate(true);
                let _: () = msg_send![&*button, setImage: &*image];
                // (NSImageLeft.)
                let _: () = msg_send![&*button, setImagePosition: 2usize];
            }
            *item = Some(new);
        }
        let Some(item) = item.as_ref() else {
            return;
        };
        let button: Option<Retained<AnyObject>> = msg_send![&**item, button];
        if let Some(button) = button {
            let _: () = msg_send![&*button, setTitle: &*NSString::from_str(&shown.title)];
            let _: () = msg_send![&*button, setToolTip: &*NSString::from_str(&shown.tooltip)];
        }
        let menu: Retained<NSMenu> = make_dock_menu(shown.menu);
        // (Else a line that only says something could be chosen.)
        menu.setAutoenablesItems(false);
        let _: () = msg_send![&**item, setMenu: &*menu];
    });
}
