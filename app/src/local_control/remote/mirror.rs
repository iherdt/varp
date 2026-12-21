//! Live copy of one terminal pane for a remote client.
//!
//! A subscription answers with a snapshot of what the pane shows, written as
//! the escape sequences that repaint it, and then forwards every byte the pty
//! produces. A terminal emulator on the client that is fed the snapshot and
//! then the stream ends up showing what the pane shows.
//!
//! The snapshot is taken and the tap is registered under one lock of the
//! terminal model, which is the lock the pty reader holds while it parses, so
//! no byte is lost or sent twice at the seam.

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;

use base64::Engine as _;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use warp_terminal::model::TermMode;
use warp_terminal::model::grid::grid_handler::GridHandler;
use warp_terminal::model::grid::{Dimensions as _, RespectDisplayedOutput};
use warp_terminal::model::index::Point;
use warp_terminal::model::secrets::RespectObfuscatedSecrets;

use super::ops::PaneRef;
use super::{BridgeSpawner, OpError};
use crate::terminal::model::TerminalModel;

/// Lines of block output included in the snapshot of a pane that is not
/// running a full-screen program.
const SNAPSHOT_BLOCK_LINES: usize = 400;

/// Blocks looked at, newest first, to collect those lines.
const SNAPSHOT_MAX_BLOCKS: usize = 30;

/// Raw bytes forwarded in one event at most.
const MAX_EVENT_BYTES: usize = 48 * 1024;

/// Batches waiting in a tap beyond which the client is told to subscribe again.
const MAX_PENDING_BATCHES: usize = 2048;

pub(super) async fn subscribe(
    pane: PaneRef,
    key: String,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>), OpError> {
    let (snapshot, tap_rx) = spawner
        .spawn(move |_, ctx| {
            let terminal_view = pane.terminal_view(ctx)?;
            let model = terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
            // Bounded: a phone that does not read stops getting output once this is
            // full (the terminal drops a tap it cannot send to), and is then told to
            // subscribe again below.
            let (tap_tx, tap_rx) = async_channel::bounded::<Arc<Vec<u8>>>(MAX_PENDING_BATCHES + 2);
            let mut model = model.lock();
            let snapshot = snapshot(&model);
            model.add_remote_mirror_tap(tap_tx);
            Ok::<_, OpError>((snapshot, tap_rx))
        })
        .await
        .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))??;

    let task = tokio::spawn(forward(key.clone(), tap_rx, out_tx));
    let mut answer = snapshot;
    answer["sub"] = json!(key);
    Ok((answer, task))
}

async fn forward(
    key: String,
    tap_rx: async_channel::Receiver<Arc<Vec<u8>>>,
    out_tx: mpsc::Sender<String>,
) {
    let key_json = Value::String(key).to_string();
    let engine = base64::engine::general_purpose::STANDARD;
    loop {
        let Ok(first) = tap_rx.recv().await else {
            // The pane closed and its model dropped the tap.
            let _ = out_tx
                .send(format!(r#"{{"event":"closed","sub":{key_json}}}"#))
                .await;
            return;
        };
        if tap_rx.len() > MAX_PENDING_BATCHES {
            let _ = out_tx
                .send(format!(r#"{{"event":"overflow","sub":{key_json}}}"#))
                .await;
            return;
        }
        let mut bytes = first.as_ref().clone();
        while bytes.len() < MAX_EVENT_BYTES {
            match tap_rx.try_recv() {
                Ok(more) => bytes.extend_from_slice(&more),
                Err(_) => break,
            }
        }
        let line = format!(
            r#"{{"event":"output","sub":{key_json},"data":"{}"}}"#,
            engine.encode(&bytes)
        );
        if out_tx.send(line).await.is_err() {
            return;
        }
    }
}

/// What the pane shows now, as bytes that repaint it on an empty terminal of
/// the same size.
fn snapshot(model: &TerminalModel) -> Value {
    let size = model.block_list().size();
    let (rows, cols) = (size.rows(), size.columns());
    let alt_screen = model.is_alt_screen_active();
    let mut data = if alt_screen {
        alt_screen_bytes(model)
    } else {
        block_list_bytes(model)
    };
    data.extend_from_slice(mode_bytes(model).as_bytes());
    let mouse = [
        TermMode::MOUSE_REPORT_CLICK,
        TermMode::MOUSE_DRAG,
        TermMode::MOUSE_MOTION,
    ]
    .into_iter()
    .any(|mode| model.is_term_mode_set(mode));
    json!({
        "rows": rows,
        "cols": cols,
        "alt_screen": alt_screen,
        "modes": {
            "mouse": mouse,
            "bracketed_paste": model.is_term_mode_set(TermMode::BRACKETED_PASTE),
            "app_cursor": model.is_term_mode_set(TermMode::APP_CURSOR),
        },
        "data": base64::engine::general_purpose::STANDARD.encode(data),
    })
}

/// The input modes the program in the pane has switched on, as the sequences
/// that switch them on. A viewer's terminal that replays the snapshot then
/// encodes arrow keys, pastes and the mouse wheel the way the program expects.
/// They change nothing on screen, so they go after the picture.
fn mode_bytes(model: &TerminalModel) -> String {
    const MODES: &[(TermMode, u16)] = &[
        (TermMode::APP_CURSOR, 1),
        (TermMode::MOUSE_REPORT_CLICK, 1000),
        (TermMode::MOUSE_DRAG, 1002),
        (TermMode::MOUSE_MOTION, 1003),
        (TermMode::SGR_MOUSE, 1006),
        (TermMode::BRACKETED_PASTE, 2004),
    ];
    // Every reset comes before the first set: terminals keep the three mouse
    // tracking modes as one setting, so resetting 1003 after setting 1002
    // would switch the mouse off again.
    let mut out = String::new();
    for wanted in [false, true] {
        for (mode, number) in MODES {
            if model.is_term_mode_set(*mode) == wanted {
                let state = if wanted { 'h' } else { 'l' };
                let _ = write!(out, "\x1b[?{number}{state}");
            }
        }
    }
    out
}

/// The rows a full-screen program shows, as plain text. Empty for a shell at its prompt.
pub(super) fn screen_rows(model: &TerminalModel) -> Vec<String> {
    if !model.is_alt_screen_active() {
        return Vec::new();
    }
    let grid = model.alt_screen().grid_handler();
    let first = grid.history_size();
    rows_of(grid, first..first + grid.visible_rows())
}

/// The rows a program shows, full-screen or not, and how wide they are. For
/// one that draws into its block these are the last rows of the block, as
/// many as the pane has. Empty when nothing runs.
pub(super) fn program_rows(model: &TerminalModel) -> (Vec<String>, usize) {
    let size = model.block_list().size();
    let rows = if model.is_alt_screen_active() {
        screen_rows(model)
    } else {
        let block = model.block_list().active_block();
        if block.is_active_and_long_running() {
            let output = block.output_grid();
            let end = output.len();
            rows_of(output.grid_handler(), end.saturating_sub(size.rows())..end)
        } else {
            Vec::new()
        }
    };
    (rows, size.columns())
}

fn rows_of(grid: &GridHandler, rows: Range<usize>) -> Vec<String> {
    let columns = grid.columns();
    if columns == 0 {
        return Vec::new();
    }
    rows.map(|row| {
        grid.bounds_to_string(
            Point::new(row, 0),
            Point::new(row, columns - 1),
            false, /* include_esc_sequences */
            RespectObfuscatedSecrets::No,
            false,
            RespectDisplayedOutput::No,
        )
        .trim_end_matches(['\r', '\n'])
        .to_owned()
    })
    .collect()
}

/// A full-screen program (tmux, vim, mosh): every visible row, placed by
/// absolute cursor moves, then the cursor.
fn alt_screen_bytes(model: &TerminalModel) -> Vec<u8> {
    let grid = model.alt_screen().grid_handler();
    let columns = grid.columns();
    let visible_rows = grid.visible_rows();
    let first_row = grid.history_size();

    let mut out = String::from("\x1b[?1049h\x1b[0m\x1b[H\x1b[2J");
    if columns > 0 {
        for screen_row in 0..visible_rows {
            let row = first_row + screen_row;
            let text = grid.bounds_to_string(
                Point::new(row, 0),
                Point::new(row, columns - 1),
                true,
                RespectObfuscatedSecrets::No,
                false,
                RespectDisplayedOutput::No,
            );
            let text = text.trim_end_matches(['\r', '\n']);
            if text.is_empty() {
                continue;
            }
            let _ = write!(out, "\x1b[{};1H\x1b[0m{text}", screen_row + 1);
        }
    }
    let cursor = grid.cursor_point();
    let _ = write!(
        out,
        "\x1b[0m\x1b[{};{}H",
        cursor.row.saturating_sub(first_row) + 1,
        cursor.col + 1
    );
    out.into_bytes()
}

/// A shell at its prompt: the most recent blocks, oldest first, as plain
/// terminal output.
fn block_list_bytes(model: &TerminalModel) -> Vec<u8> {
    let mut parts: Vec<String> = Vec::new();
    let mut lines = 0usize;
    let transcript_scope = model.block_list().transcript_scope();
    for block in model
        .block_list()
        .blocks()
        .iter()
        .rev()
        .filter(|block| block.is_visible(transcript_scope))
        .take(SNAPSHOT_MAX_BLOCKS)
    {
        if lines >= SNAPSHOT_BLOCK_LINES {
            break;
        }
        let budget = SNAPSHOT_BLOCK_LINES - lines;
        let command = block
            .prompt_and_command_grid()
            .contents_to_string(true, None);
        let output = block.output_grid().contents_to_string(true, Some(budget));
        let mut text = String::new();
        for piece in [command, output] {
            let piece = piece.trim_end_matches(['\r', '\n']);
            if piece.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push_str("\r\n");
            }
            text.push_str(piece);
        }
        if text.is_empty() {
            continue;
        }
        lines += text.matches('\n').count() + 1;
        parts.push(text);
    }
    parts.reverse();

    let mut out = String::from("\x1b[?1049l\x1b[0m\x1b[H\x1b[2J");
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push_str("\r\n");
        }
        // Grid text uses bare newlines; a terminal needs the carriage return too.
        let mut previous = '\0';
        for character in part.chars() {
            if character == '\n' && previous != '\r' {
                out.push('\r');
            }
            out.push(character);
            previous = character;
        }
        out.push_str("\x1b[0m");
    }
    out.into_bytes()
}
