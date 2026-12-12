//! A terminal size asked for by a remote viewer of the pane.
//!
//! The phone app shows a pane on a screen that fits about 55 columns. Mirroring
//! a 130-column pane there gives text too small to read, so the app may ask the
//! pane to use a smaller size for as long as it is looking. The shell and its
//! programs are told the new size like after any window resize, and draw for
//! it; on this Mac the pane keeps its place and shows the smaller screen in its
//! top-left corner. Releasing the request brings back the pane's own size.

use warpui::ViewContext;

use super::TerminalView;

impl TerminalView {
    /// Sets or releases (`None`) the size a remote viewer wants, as (rows, cols),
    /// and returns the size now in effect, as (rows, cols).
    pub(crate) fn set_remote_size_override(
        &mut self,
        size: Option<(usize, usize)>,
        ctx: &mut ViewContext<Self>,
    ) -> (usize, usize) {
        if self.remote_size_override != size {
            self.remote_size_override = size;
            self.refresh_size(ctx);
            ctx.notify();
        }
        (self.size_info.rows, self.size_info.columns)
    }

    pub(crate) fn has_remote_size_override(&self) -> bool {
        self.remote_size_override.is_some()
    }
}
