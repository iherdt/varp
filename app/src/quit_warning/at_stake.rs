//! Fork (remote bridge): what closing takes away, for a phone that asks about it itself.
//!
//! It lives below `quit_warning` to reach what the Mac's own question is made of.

use warpui::{AppContext, SingletonEntity as _};

use super::UnsavedStateSummary;
use crate::settings::CodeSettings;
use crate::terminal::general_settings::GeneralSettings;

/// What the Mac's own question would be about.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AtStake {
    /// How many programs still run there.
    pub running: usize,
    /// Whether changes to files are not saved.
    pub unsaved: bool,
}

impl UnsavedStateSummary<'_> {
    /// Nothing where the person switched the question off. What can be saved by itself is saved
    /// first, as it is for the Mac's own question.
    pub(crate) fn at_stake(&self, ctx: &mut AppContext) -> AtStake {
        let unsaved = if *CodeSettings::as_ref(ctx).auto_save {
            let mut remain = false;
            for code_view in self.scope.code_view_handles(ctx) {
                remain |= code_view.update(ctx, |view, ctx| view.auto_save_all_unsaved_tabs(ctx));
            }
            for review_view in self.scope.code_review_view_handles(ctx) {
                review_view.update(ctx, |view, ctx| view.auto_save_all_unsaved_files(ctx));
            }
            remain
        } else {
            self.unsaved_code_changes
        };
        if !*GeneralSettings::as_ref(ctx).show_warning_before_quitting {
            return AtStake::default();
        }
        AtStake {
            running: self.total_long_running_commands,
            unsaved,
        }
    }
}
