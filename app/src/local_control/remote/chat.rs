//! A Claude Code session as a conversation for a remote client.
//!
//! `chat.open` answers with the end of the session's history and then sends
//! every new item as an event, until `chat.close` or the end of the
//! connection. `chat.earlier` gives the part before what a client has, a page
//! at a time. The session file is read, never written; see `transcript`.
//! For a pane that shows a session on another machine, a copy of that
//! machine's file is read; see `far`.

use std::io::Read as _;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::ops::PaneRef;
use super::transcript::{self, History, Places};
use super::{BridgeSpawner, OpError, OpResult, far, mirror, sessions};

/// How often the session file is looked at for new lines.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(300);

/// What a `chat.open` or `chat.close` request means: the session in a pane
/// (`tab`, and `pane` for one that is not the tab's active one), or a session
/// by its id or the start of it (`session`).
pub(super) enum Target {
    Pane(PaneRef),
    Session(String),
}

impl Target {
    pub fn from_args(args: &Value) -> Result<Self, OpError> {
        match args.get("session").and_then(Value::as_str) {
            Some(id) if transcript::valid_id(id) => Ok(Self::Session(id.to_owned())),
            Some(_) => Err(OpError::bad_request(
                "session: a session id or the start of one, 8 characters or more",
            )),
            None => Ok(Self::Pane(PaneRef::from_args(args)?)),
        }
    }

    /// The key of the subscription.
    pub fn key(&self) -> String {
        match self {
            Self::Pane(pane) => format!("chat:{}", pane.key()),
            Self::Session(id) => format!("chat:session:{id}"),
        }
    }
}

/// What the app knows about a pane: its shell and the rows it shows.
pub(super) async fn seen(
    pane: &PaneRef,
    spawner: &BridgeSpawner,
) -> Result<(Option<u32>, Vec<String>), OpError> {
    let pane = pane.clone();
    spawner
        .spawn(move |_, ctx| {
            let terminal_view = pane.terminal_view(ctx)?;
            let model = terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
            let model = model.lock();
            let shell = model.shell_process_info().map(|info| info.pid);
            Ok::<_, OpError>((shell, mirror::screen_rows(&model)))
        })
        .await
        .map_err(|_| OpError::new("app_closing", "Warp is shutting down"))?
}

pub(super) async fn open(
    target: Target,
    key: String,
    spawner: BridgeSpawner,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>, Source), OpError> {
    let seen = match &target {
        Target::Session(_) => None,
        Target::Pane(pane) => Some(seen(pane, &spawner).await?),
    };
    let found = tokio::task::spawn_blocking(move || {
        let home = dirs::home_dir().ok_or_else(|| OpError::new("unavailable", "no home folder"))?;
        let unreadable = |err: std::io::Error| {
            OpError::new(
                "unavailable",
                format!("the session file could not be read: {err}"),
            )
        };
        let id = match (target, seen) {
            (Target::Session(id), _) => id,
            (Target::Pane(_), Some((shell, rows))) => {
                let processes = sessions::processes();
                let here = sessions::resolve(
                    shell,
                    &rows,
                    &sessions::records(&home),
                    &processes,
                    sessions::tmux_location,
                );
                match here {
                    Some(id) => id,
                    None => {
                        // Not a session of this Mac. The pane may show one of
                        // the machine it is connected to.
                        let name = sessions::name_on_screen(&rows).ok_or_else(|| {
                            OpError::not_found("no Claude Code session was found in this pane")
                        })?;
                        let route = shell
                            .and_then(|shell| far::route(shell, &processes, far::args_of))
                            .ok_or_else(|| {
                                OpError::not_found(format!(
                                    "the session {name} does not run on this Mac, and the pane \
                                     shows no ssh or mosh connection to follow"
                                ))
                            })?;
                        let (id, feed) =
                            far::open(&route, &name).map_err(|missing| match missing {
                                far::Missing::Machine => OpError::not_found(
                                    "the machine this pane is connected to did not answer (this \
                                     Mac must be able to log in there with ssh without a password)",
                                ),
                                far::Missing::Session => OpError::not_found(format!(
                                    "no running session {name} was found on the machine this \
                                     pane is connected to"
                                )),
                                far::Missing::File => {
                                    OpError::not_found("that session has no file on its machine")
                                }
                            })?;
                        let history =
                            transcript::history(feed.path(), Places::Marked).map_err(unreadable)?;
                        let source = Source::Far(route, id.clone());
                        return Ok((id, history, Some(feed), source));
                    }
                }
            }
            (Target::Pane(_), None) => return Err(OpError::not_found("the pane is gone")),
        };
        let path = transcript::session_file(&home, &id)
            .ok_or_else(|| OpError::not_found("that session has no file on this Mac"))?;
        let history = transcript::history(&path, Places::Own).map_err(unreadable)?;
        let session = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        Ok::<_, OpError>((session, history, None, Source::Here(path)))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the session file could not be read"))??;
    let (session, mut history, feed, source) = found;
    let answer = json!({
        "sub": key,
        "session": session,
        "items": std::mem::take(&mut history.items),
        "meta": history.meta.take(),
        "earlier": history.earlier,
    });
    let task = tokio::spawn(follow(key, history, feed, out_tx));
    Ok((answer, task, source))
}

/// Where the file of an open conversation is: what `chat.earlier` reads.
#[derive(Clone)]
pub(super) enum Source {
    Here(std::path::PathBuf),
    /// On the machine this road leads to, the session with this id.
    Far(far::Route, String),
}

/// `chat.earlier`: the part of the history that ends before the place
/// `before`, which the answer to `chat.open` or to the last `chat.earlier`
/// gave as `earlier`.
pub(super) async fn earlier(source: Source, before: u64) -> OpResult {
    let page = tokio::task::spawn_blocking(move || match source {
        Source::Here(path) => transcript::earlier(before, |from, before| {
            transcript::lines_between(&path, from, before).map_err(|err| {
                OpError::new(
                    "unavailable",
                    format!("the session file could not be read: {err}"),
                )
            })
        }),
        Source::Far(route, id) => transcript::earlier(before, |from, before| {
            far::lines_between(&route, &id, from, before).ok_or_else(|| {
                OpError::new(
                    "unavailable",
                    "the machine this session runs on did not give the earlier part",
                )
            })
        }),
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the session file could not be read"))??;
    Ok(json!({ "items": page.items, "earlier": page.earlier }))
}

/// `_feed` keeps the copy of a far session's file growing for as long as it
/// is followed.
async fn follow(
    key: String,
    mut history: History,
    _feed: Option<far::Feed>,
    out_tx: mpsc::Sender<String>,
) {
    let mut chunk = vec![0u8; 256 * 1024];
    loop {
        // The first look comes after the answer to `chat.open` has been queued.
        tokio::time::sleep(FOLLOW_INTERVAL).await;
        let mut items: Vec<Value> = Vec::new();
        loop {
            // A local file: the read returns at once.
            let Ok(count) = history.file.read(&mut chunk) else {
                return;
            };
            if count == 0 {
                break;
            }
            history.rest.extend_from_slice(&chunk[..count]);
            while let Some(end) = history.rest.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = history.rest.drain(..=end).collect();
                items.extend(history.reader.items(&line));
            }
        }
        if items.is_empty() {
            continue;
        }
        let event = json!({ "event": "chat", "sub": key, "items": items });
        if out_tx.send(event.to_string()).await.is_err() {
            return;
        }
    }
}

pub(super) fn closed(was_open: bool) -> OpResult {
    Ok(json!({ "was_open": was_open }))
}
