//! Whether the person is there: at this Mac, or at another computer in a
//! terminal that is connected to this Mac. While they are, a phone is told
//! nothing.
//!
//! - At this Mac: its keyboard or mouse were used a moment ago, by a hand and
//!   not by a program.
//! - Elsewhere: a client of tmux, screen or another keeper of sessions that
//!   does not run inside this app took input a moment ago. Somebody who works
//!   in sessions of this Mac from another computer (`ssh`, `mosh`) is attached
//!   with such clients. A client inside the app says nothing: what is typed
//!   into it comes from this Mac's own keyboard, or from the phone.

use std::time::Duration;

use super::super::keeper::Look;

/// Input this long ago or less means the person is there.
pub(super) const THERE: Duration = Duration::from_secs(120);

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(source: i32, event: u32) -> f64;
}

/// How long ago keyboard or mouse of this Mac were last used by a hand.
///
/// Asked of the hardware's own state and for the kinds of event a hand makes: a
/// key going down, the pointer moving, a button, the wheel. The system's one
/// number for "idle" will not do: programs that keep a Mac awake, or that check
/// that its input still works, post events of their own every few seconds (a
/// key going up, a modifier), and with them a Mac never looks left alone.
fn since_input_here() -> Option<Duration> {
    #[cfg(target_os = "macos")]
    {
        // kCGEventSourceStateHIDSystemState: what the hardware sent, without
        // what programs posted.
        const HARDWARE: i32 = 1;
        // Left and right button down, pointer moved, dragged, key down, wheel,
        // another button down.
        const BY_HAND: [u32; 7] = [1, 3, 5, 6, 10, 22, 25];
        BY_HAND
            .iter()
            .map(|kind| {
                // SAFETY: the function takes two plain numbers and reads the
                // system's own counters.
                unsafe { CGEventSourceSecondsSinceLastEventType(HARDWARE, *kind) }
            })
            .filter(|seconds| seconds.is_finite() && *seconds >= 0.)
            .min_by(f64::total_cmp)
            .map(Duration::from_secs_f64)
    }
    #[cfg(not(target_os = "macos"))]
    None
}

/// Whether nobody is there. Not for the app's own thread.
pub(super) fn away(look: &Look) -> bool {
    let here = since_input_here();
    if here.is_some_and(|ago| ago < THERE) {
        return false;
    }
    let elsewhere = look.typed_elsewhere(std::process::id());
    !elsewhere.is_some_and(|ago| ago < THERE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cargo test -p warp --lib who_is_there -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn who_is_there() {
        let look = Look::here().expect("a list of what runs");
        println!("here: {:?}", since_input_here());
        println!(
            "elsewhere (every client counts for a test program): {:?}",
            look.typed_elsewhere(std::process::id())
        );
        println!("away: {}", away(&look));
    }
}
