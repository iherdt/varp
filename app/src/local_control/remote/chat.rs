//! The session of an agent as a conversation for a remote client.
//!
//! `chat.open` answers with the end of the session's history and then sends
//! every new item as an event, until `chat.close` or the end of the
//! connection. `chat.earlier` gives the part before what a client has, a page
//! at a time. The session file is read, never written; see `transcript`.
//! For a pane that shows a session on another machine, a copy of that
//! machine's file is read; see `far`.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::agent::which::{self, Runs};
use super::agent::{codex, live};
use super::keeper::{self, Look};
use super::ops::PaneRef;
use super::transcript::{self, History, Lines, Places};
use super::{BridgeSpawner, OpError, OpResult, far, mirror, pictures};
use warp_terminal::model::TermMode;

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

/// What the app knows about a pane.
pub(super) struct Seen {
    pub shell: Option<u32>,
    /// The rows it shows.
    pub rows: Vec<String>,
    /// The title the program in it gave.
    pub title: String,
    /// Whether the program in it has asked for keys in the kitty protocol.
    pub reads_kitty_keys: bool,
}

impl Seen {
    /// What of it helps to tell what the pane shows.
    pub(super) fn on_screen(&self) -> keeper::Seen {
        keeper::Seen::on(&self.title, &self.rows)
    }
}

pub(super) async fn seen(pane: &PaneRef, spawner: &BridgeSpawner) -> Result<Seen, OpError> {
    let pane = pane.clone();
    spawner
        .spawn(move |_, ctx| {
            let terminal_view = pane.terminal_view(ctx)?;
            let model = terminal_view.read(ctx, |terminal_view, _| terminal_view.model.clone());
            let model = model.lock();
            let shell = model.shell_process_info().map(|info| info.pid);
            Ok::<_, OpError>(Seen {
                shell,
                rows: mirror::screen_rows(&model),
                title: model.terminal_title().unwrap_or_default(),
                reads_kitty_keys: model.is_term_mode_set(TermMode::KEYBOARD_DISAMBIGUATE_ESCAPE),
            })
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
    let unseen = || OpError::new("unavailable", "the pane could not be looked at");
    let seen = match seen {
        Some(seen) => {
            let (look, on_screen, runs) = tokio::task::spawn_blocking(move || {
                let look = Look::here()?;
                let on_screen = seen.on_screen();
                let reports = dirs::home_dir()
                    .map(|home| live::reports(&home, &look.processes))
                    .unwrap_or_default();
                let runs = which::runs_here(&look, seen.shell, &on_screen, &reports);
                // A tmux that does not answer is not the same as no agent.
                let silent = |shell| look.silent_in(shell, &on_screen).is_some();
                if runs.is_none() && seen.shell.is_some_and(silent) {
                    return None;
                }
                Some((look, (seen.shell, on_screen), runs))
            })
            .await
            .ok()
            .flatten()
            .ok_or_else(unseen)?;
            let record = match runs {
                Some(Runs::Live(report)) => {
                    let file = report.chat().ok_or_else(|| {
                        OpError::not_found("the agent in this pane gives no conversation")
                    })?;
                    return open_reported(report.session(), file, key, out_tx).await;
                }
                Some(Runs::Codex(running)) => {
                    let thread = codex::conversation(running).await.ok_or_else(|| {
                        OpError::not_found(
                            "the conversation of the Codex in this pane is not known",
                        )
                    })?;
                    let (answer, task, past) = codex::open_chat(thread, key, out_tx).await?;
                    return Ok((answer, task, Source::Codex(past)));
                }
                Some(Runs::Claude(record)) => Some(record),
                None => None,
            };
            Some((look, on_screen, record))
        }
        None => None,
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
            (Target::Pane(_), Some((look, (shell, on_screen), record))) => {
                match record {
                    Some(record) => record.session,
                    None => {
                        // Not a session of this Mac. The pane may show one of
                        // the machine it is connected to. Which one, is asked where it is
                        // asked for every pane: while a question hides the name on the
                        // screen, the session the pane showed last is it.
                        // Not `not_found`: that there is no conversation is not known. A phone
                        // keeps what it has of it.
                        let away = || {
                            OpError::new(
                                "unreached",
                                "the machine this pane is connected to did not answer (this \
                                 Mac must be able to log in there with ssh without a password)",
                            )
                        };
                        let shows = which::runs_far(&look, shell, &on_screen, far::sessions);
                        let session = match shows {
                            which::Far::Shows(session) => session,
                            // The list did not come. The call for the conversation asks the
                            // machine once more itself.
                            which::Far::Silent(Some(before)) => before,
                            which::Far::Silent(None) => return Err(away()),
                            which::Far::Nothing => {
                                let name = on_screen.named.clone().ok_or_else(|| {
                                    OpError::not_found(
                                        "no Claude Code session was found in this pane",
                                    )
                                })?;
                                let connected = shell
                                    .and_then(|shell| far::route(&look, shell, &on_screen))
                                    .is_some();
                                return Err(OpError::not_found(if connected {
                                    format!(
                                        "no running session {name} was found on the machine \
                                         this pane is connected to"
                                    )
                                } else {
                                    format!(
                                        "the session {name} does not run on this Mac, and the \
                                         pane shows no ssh or mosh connection to follow"
                                    )
                                }));
                            }
                        };
                        let which::FarSession { record, route, .. } = *session;
                        let name = record.name;
                        let (id, feed) =
                            far::open_session(&route, &record.session).map_err(|missing| {
                                match missing {
                                    far::Missing::Machine => away(),
                                    far::Missing::Session => OpError::not_found(format!(
                                        "no running session {name} was found on the machine this \
                                     pane is connected to"
                                    )),
                                    far::Missing::File => OpError::not_found(
                                        "that session has no file on its machine",
                                    ),
                                }
                            })?;
                        let history =
                            transcript::history(feed.path(), Lines::Claude, Places::Marked)
                                .map_err(unreadable)?;
                        let source = Files::new(File::Far(route, id.clone()));
                        return Ok((id, history, Some(feed), source));
                    }
                }
            }
            (Target::Pane(_), None) => return Err(OpError::not_found("the pane is gone")),
        };
        let path = transcript::session_file(&home, &id)
            .ok_or_else(|| OpError::not_found("that session has no file on this computer"))?;
        let history = transcript::history(&path, Lines::Claude, Places::Own).map_err(unreadable)?;
        let session = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default()
            .to_owned();
        let source = Files::new(File::Here(path, session.clone()));
        Ok::<_, OpError>((session, history, None, source))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the session file could not be read"))??;
    let (session, mut history, feed, source) = found;
    // A short conversation that continues another session goes on in that one.
    let earlier = match history.earlier {
        Some(place) => Some(place),
        None => {
            let source = source.clone();
            tokio::task::spawn_blocking(move || source.before_the_start(0))
                .await
                .ok()
                .flatten()
        }
    };
    let answer = json!({
        "sub": key,
        "session": session,
        "items": std::mem::take(&mut history.items),
        "meta": history.meta.take(),
        "earlier": earlier,
    });
    let task = tokio::spawn(follow(key, history, feed, out_tx));
    Ok((answer, task, Source::File(source)))
}

/// The conversation an agent writes down itself (`agent::live`).
async fn open_reported(
    session: String,
    path: std::path::PathBuf,
    key: String,
    out_tx: mpsc::Sender<String>,
) -> Result<(Value, tokio::task::JoinHandle<()>, Source), OpError> {
    let source = Files::new(File::Reported(path.clone()));
    let mut history =
        tokio::task::spawn_blocking(move || transcript::history(&path, Lines::Items, Places::Own))
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| OpError::new("unavailable", "the conversation could not be read"))?;
    let answer = json!({
        "sub": key,
        "session": session,
        "items": std::mem::take(&mut history.items),
        "meta": Value::Null,
        "earlier": history.earlier,
    });
    let task = tokio::spawn(follow(key, history, None, out_tx));
    Ok((answer, task, Source::File(source)))
}

/// What `chat.earlier` reads for an open conversation.
#[derive(Clone)]
pub(super) enum Source {
    File(Files),
    Codex(Arc<codex::Past>),
}

/// How many sessions back a picture is looked for: as far as a reader is
/// likely to have gone.
const PICTURES_BACK: usize = 3;

impl Source {
    /// For tests: a place that nothing is read from, on this computer or on another machine.
    #[cfg(test)]
    pub(super) fn of_nothing(here: bool) -> Self {
        let file = match here {
            true => File::Reported(std::path::PathBuf::new()),
            false => File::Far(far::Route(Vec::new()), String::new()),
        };
        Self::File(Files::new(file))
    }

    /// The session runs on this computer, and the files its messages name are here.
    pub(super) fn is_here(&self) -> bool {
        match self {
            Self::File(files) => !matches!(files.file, File::Far(..)),
            Self::Codex(_) => true,
        }
    }

    /// The records of the conversation that name the step `id`: with its call, and with what came
    /// back (see `steps`).
    pub(super) fn records_of(&self, id: &str) -> Vec<Vec<u8>> {
        let Self::File(files) = self else {
            return Vec::new();
        };
        (0..=PICTURES_BACK)
            .map_while(|back| files.file(back))
            .map(|file| match file {
                File::Here(path, _) => pictures::records_with(&path, id, "\"message\""),
                File::Far(route, session) => far::records_with(&route, &session, id),
                File::Reported(_) => Vec::new(),
            })
            .find(|lines| !lines.is_empty())
            .unwrap_or_default()
    }

    /// The records of the conversation that may hold a picture of the item
    /// `id` (see `pictures`). Not for the app's own thread.
    pub(super) fn lines_with(&self, id: &str) -> Vec<Vec<u8>> {
        let Self::File(files) = self else {
            return Vec::new();
        };
        (0..=PICTURES_BACK)
            .map_while(|back| files.file(back))
            .map(|file| match file {
                File::Here(path, _) => pictures::lines_with(&path, id),
                File::Far(route, session) => far::lines_with(&route, &session, id),
                File::Reported(_) => Vec::new(),
            })
            .find(|lines| !lines.is_empty())
            .unwrap_or_default()
    }
}

/// Where the file of an open conversation is, and the files of the sessions
/// it continues.
#[derive(Clone)]
pub(super) struct Files {
    file: File,
    /// The sessions it continues, the nearest first, as far as they have been
    /// looked up.
    before: Arc<Mutex<Vec<String>>>,
    /// What the start of a file repeats of the session before it (see
    /// `transcript::ids_of`), by how many sessions back that file is.
    repeated: Arc<Mutex<HashMap<usize, Arc<HashSet<String>>>>>,
}

/// The file of a session.
#[derive(Clone)]
enum File {
    /// On this Mac, the session with this id.
    Here(std::path::PathBuf, String),
    /// On the machine this road leads to, the session with this id.
    Far(far::Route, String),
    /// One an agent writes itself.
    Reported(std::path::PathBuf),
}

impl File {
    fn lines(&self) -> Lines {
        match self {
            Self::Here(..) | Self::Far(..) => Lines::Claude,
            Self::Reported(_) => Lines::Items,
        }
    }

    /// The session this one continues, and the place in its file up to which
    /// it is the same conversation (`transcript::origin`).
    fn origin(&self) -> Option<(String, u64)> {
        match self {
            Self::Here(path, id) => {
                let home = dirs::home_dir()?;
                transcript::origin(path, id, |id| transcript::session_file(&home, id))
            }
            Self::Far(route, id) => far::origin(route, id),
            Self::Reported(_) => None,
        }
    }

    /// The file of another session of the same machine.
    fn of(&self, id: &str) -> Option<Self> {
        match self {
            Self::Here(..) => {
                let path = transcript::session_file(&dirs::home_dir()?, id)?;
                Some(Self::Here(path, id.to_owned()))
            }
            Self::Far(route, _) => Some(Self::Far(route.clone(), id.to_owned())),
            Self::Reported(_) => None,
        }
    }

    fn lines_between(&self, from: u64, before: u64) -> Result<(u64, Vec<(u64, Vec<u8>)>), OpError> {
        match self {
            Self::Here(path, _) | Self::Reported(path) => {
                transcript::lines_between(path, self.lines(), from, before).map_err(|err| {
                    OpError::new(
                        "unavailable",
                        format!("the session file could not be read: {err}"),
                    )
                })
            }
            Self::Far(route, id) => far::lines_between(route, id, from, before).ok_or_else(|| {
                OpError::new(
                    "unavailable",
                    "the machine this session runs on did not give the earlier part",
                )
            }),
        }
    }
}

impl Files {
    fn new(file: File) -> Self {
        Self {
            file,
            before: Arc::default(),
            repeated: Arc::default(),
        }
    }

    fn known(&self, back: usize) -> Option<String> {
        self.before.lock().ok()?.get(back).cloned()
    }

    fn learned(&self, back: usize, id: &str) {
        if let Ok(mut before) = self.before.lock() {
            if before.len() == back {
                before.push(id.to_owned());
            }
        }
    }

    /// The file `back` sessions back: 0 is the conversation's own.
    fn file(&self, back: usize) -> Option<File> {
        let mut file = self.file.clone();
        for step in 0..back {
            let id = match self.known(step) {
                Some(id) => id,
                None => {
                    let (id, _) = file.origin()?;
                    self.learned(step, &id);
                    id
                }
            };
            file = file.of(&id)?;
        }
        Some(file)
    }

    /// The ids of the items at the start of the file `back` sessions back.
    fn repeated(&self, back: usize) -> Arc<HashSet<String>> {
        if let Some(known) = self
            .repeated
            .lock()
            .ok()
            .and_then(|known| known.get(&back).cloned())
        {
            return known;
        }
        let Some(lines) = self
            .file(back)
            .and_then(|file| file.lines_between(0, transcript::START_BYTES).ok())
        else {
            // Not kept: the next part asks again.
            return Arc::default();
        };
        let found = Arc::new(transcript::ids_of(&lines.1));
        if let Ok(mut known) = self.repeated.lock() {
            known.insert(back, found.clone());
        }
        found
    }

    /// The place a client asks with for what is before the start of the file
    /// `back` sessions back, when that session continues another one.
    fn before_the_start(&self, back: usize) -> Option<u64> {
        let (id, before) = self.file(back)?.origin()?;
        self.learned(back, &id);
        transcript::place(back + 1, before)
    }
}

/// The longest chain of sessions, each continuing the one before, that `chat.earlier`
/// goes back through.
const MOST_SESSIONS_BACK: usize = 64;

/// `chat.earlier`: the part of the history that ends before the place
/// `before`, which the answer to `chat.open` or to the last `chat.earlier`
/// gave as `earlier`. Where a session's file begins with the summary of the
/// session it continues, the history goes on in that session's file.
pub(super) async fn earlier(source: Source, before: u64) -> OpResult {
    let source = match source {
        Source::File(files) => files,
        Source::Codex(past) => return past.earlier(before).await,
    };
    let (items, earlier) = tokio::task::spawn_blocking(move || {
        let (back, before) = transcript::place_parts(before);
        // A place a client made up must not walk a long (or circular) chain of sessions,
        // each a read, and over ssh for a session on another machine.
        if back > MOST_SESSIONS_BACK {
            return Err(OpError::bad_request(
                "before: not a place this conversation gave",
            ));
        }
        let file = source.file(back).ok_or_else(|| {
            OpError::new(
                "unavailable",
                "the session this conversation continues was not found",
            )
        })?;
        let mut page = transcript::earlier(before, file.lines(), |from, before| {
            file.lines_between(from, before)
        })?;
        if back > 0 {
            // The session that continues this one has its last messages again.
            let repeated = source.repeated(back - 1);
            page.items
                .retain(|item| !item["id"].as_str().is_some_and(|id| repeated.contains(id)));
        }
        let earlier = match page.earlier {
            Some(place) => transcript::place(back, place),
            None => source.before_the_start(back),
        };
        Ok::<_, OpError>((page.items, earlier))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the session file could not be read"))??;
    Ok(json!({ "items": items, "earlier": earlier }))
}

/// `feed` keeps the copy of a far session's file growing for as long as it
/// is followed. The call that fills it may stop (the connection broke): it is started again,
/// and the client is told nothing, since nothing has changed for it. Only when that keeps
/// failing is the client told that the conversation is no longer followed, with the event a
/// subscription to a pane ends with too, and why: `{"event":"closed","sub":KEY,"error":{...}}`.
async fn follow(
    key: String,
    mut history: History,
    mut feed: Option<far::Feed>,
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
        if !items.is_empty() {
            let event = json!({ "event": "chat", "sub": key, "items": items });
            if out_tx.send(event.to_string()).await.is_err() {
                return;
            }
        }
        if !tended(&mut feed).await {
            let _ = out_tx.send(lost(&key)).await;
            return;
        }
    }
}

/// Looks after the call that fills the copy of a far conversation, and starts it again when
/// that is due. `false` when it has been given up: the copy grows no more.
async fn tended(feed: &mut Option<far::Feed>) -> bool {
    let Some(mut copy) = feed.take() else {
        return true;
    };
    let copy = match copy.tend() {
        far::Tend::Runs | far::Tend::Waits => copy,
        // The far machine is asked: not on a thread that others wait for.
        far::Tend::Due => {
            let resumed = tokio::task::spawn_blocking(move || {
                copy.resume();
                copy
            });
            match resumed.await {
                Ok(copy) => copy,
                Err(_) => return false,
            }
        }
        far::Tend::Lost => return false,
    };
    *feed = Some(copy);
    true
}

/// What a client is told when a far conversation is no longer followed.
fn lost(key: &str) -> String {
    json!({
        "event": "closed",
        "sub": key,
        "error": {
            "code": "unavailable",
            "message": "the machine this conversation runs on is not reached any more; \
                        open the conversation again to go on",
        },
    })
    .to_string()
}

pub(super) fn closed(was_open: bool) -> OpResult {
    Ok(json!({ "was_open": was_open }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A far conversation that is given up says so, under the key of its subscription and
    /// with a reason a client can show.
    #[test]
    fn a_conversation_that_is_no_longer_followed_says_so() {
        let said: Value = serde_json::from_str(&lost("chat:2:1")).unwrap();
        assert_eq!(said["event"], "closed");
        assert_eq!(said["sub"], "chat:2:1");
        assert_eq!(said["error"]["code"], "unavailable");
        assert!(
            said["error"]["message"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
    }
}
