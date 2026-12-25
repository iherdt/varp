use settings::Setting as _;
use warp_terminal::model::escape_sequences::wants_old_mouse_format;
use warp_terminal::model::grid::grid_handler::TermMode;
use warpui::{AppContext, SingletonEntity};

use super::TerminalModel;
use super::alt_screen_reporting::AltScreenReporting;

pub mod alt_screen_element;

/// Determines if mouse event is intercepted based on SGR_MOUSE mode and mouse reporting setting.
pub fn should_intercept_mouse(model: &TerminalModel, shift: bool, ctx: &AppContext) -> bool {
    // Always intercept mouse for a shared session reader since their mouse events
    // will not be processed by the sharer's running terminal app.
    if model.shared_session_status().is_reader() || shift {
        return true;
    }
    // Require some level of mouse tracking to be enabled when the block list is active.
    let mouse_tracking = model.is_alt_screen_active()
        || model.is_term_mode_set(TermMode::MOUSE_REPORT_CLICK)
        || model.is_term_mode_set(TermMode::MOUSE_DRAG)
        || model.is_term_mode_set(TermMode::MOUSE_MOTION);
    let mouse_reporting_enabled = *AltScreenReporting::as_ref(ctx)
        .mouse_reporting_enabled
        .value();
    !(model.is_term_mode_set(TermMode::SGR_MOUSE) && mouse_tracking && mouse_reporting_enabled)
}

/// Determines if scroll event is intercepted. Mouse reporting must be enabled to report scroll
/// events, otherwise, always intercept scroll.
///
/// The wheel, and it alone, also goes to a program that reads the mouse in the format of before
/// SGR (`wants_old_mouse_format`). Clicks and drags stay the terminal's there, so that text is
/// selected as before.
pub fn should_intercept_scroll(model: &TerminalModel, ctx: &AppContext) -> bool {
    let reporting = AltScreenReporting::as_ref(ctx);
    if !*reporting.scroll_reporting_enabled.value() {
        return true;
    }
    let in_old_format = wants_old_mouse_format(model)
        && *reporting.mouse_reporting_enabled.value()
        && !model.shared_session_status().is_reader();
    !in_old_format && should_intercept_mouse(model, false, ctx)
}
