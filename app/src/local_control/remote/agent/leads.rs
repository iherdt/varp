//! Which sessions lead: what the computer remembers of a conversation that was told to lead.
//!
//! `agent.do` with `lead` says the words that make a session hand its work to agents of its
//! own (`screen::LEAD`). That they were said is kept here, with the time: the list of sessions
//! says it (`lead`), a second `lead` does not say the words again, and `unlead` takes the mark
//! away and says so to the session (`screen::UNLEAD`).
//!
//! A mark belongs to a conversation: the agent, and the id that agent itself gives the
//! conversation (Claude Code's session id, by which its file is found; the thread of Codex; the
//! session id in the report of an agent that reports itself). So it holds when Varp or the
//! agent is started again in the same conversation, it never goes to another conversation, and
//! a new conversation in the same tab has none. A conversation that goes on under a new id (a
//! fork, or one carried on in a new file) is another conversation here. A conversation of
//! another machine and one whose agent gives it no id get no mark: there the words are said
//! whenever they are asked for.
//!
//! The marks are in `~/.varp/leads.json`, for the owner only, written whole under another name
//! and then renamed. They are read once and kept in memory. A file that is missing or cannot be
//! read means that nobody leads.

use std::future::Future;
use std::io::Write as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::json;

use super::super::{OpError, OpResult};

/// Marks that are kept at most: with one more, the oldest goes.
const MOST: usize = 500;

const FILE: &str = "leads.json";

/// A conversation, by its agent (`claude`, `codex`, or the id an agent reports itself with) and
/// the id that agent gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Conversation {
    pub agent: String,
    pub session: String,
}

/// A conversation that leads, and since when (milliseconds since 1970).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Mark {
    agent: String,
    session: String,
    since: u64,
}

/// The marks, the oldest first, and the file they are kept in (none: they are kept nowhere).
pub(super) struct Leads {
    file: Option<PathBuf>,
    marks: Vec<Mark>,
}

impl Leads {
    /// The marks as `file` has them.
    fn open(file: Option<PathBuf>) -> Self {
        let read = file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice::<Vec<Mark>>(&bytes).ok());
        let mut marks = read.unwrap_or_default();
        let over = marks.len().saturating_sub(MOST);
        marks.drain(..over);
        Self { file, marks }
    }

    fn place(&self, agent: &str, session: &str) -> Option<usize> {
        self.marks
            .iter()
            .position(|mark| mark.agent == agent && mark.session == session)
    }

    /// Since when that conversation leads, when it does.
    fn since(&self, agent: &str, session: &str) -> Option<u64> {
        Some(self.marks[self.place(agent, session)?].since)
    }

    /// Notes that the conversation leads from `now` on. One that leads already keeps its time:
    /// that time, and whether the mark is new.
    fn mark(&mut self, of: &Conversation, now: u64) -> (u64, bool) {
        if let Some(since) = self.since(&of.agent, &of.session) {
            return (since, false);
        }
        self.marks.push(Mark {
            agent: of.agent.clone(),
            session: of.session.clone(),
            since: now,
        });
        let over = self.marks.len().saturating_sub(MOST);
        self.marks.drain(..over);
        self.keep();
        (now, true)
    }

    /// Takes the mark of a conversation away. Whether it had one.
    fn unmark(&mut self, of: &Conversation) -> bool {
        let Some(place) = self.place(&of.agent, &of.session) else {
            return false;
        };
        self.marks.remove(place);
        self.keep();
        true
    }

    fn keep(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let written = serde_json::to_vec(&self.marks)
            .map_err(std::io::Error::other)
            .and_then(|bytes| write(file, &bytes));
        if let Err(error) = written {
            log::warn!("which sessions lead was not kept: {error}");
        }
    }
}

/// Whole or not at all, and readable by this user only.
fn write(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let half = file.with_extension("json.new");
    let _ = std::fs::remove_file(&half);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&half)?;
    out.write_all(bytes)?;
    // Not `sync_all`, which on macOS has the disk empty its own cache and takes long: after a
    // crash of the app or of the system the file is whole all the same.
    // SAFETY: the file is open for as long as the call takes.
    if unsafe { libc::fsync(out.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::fs::rename(half, file)
}

fn file() -> Option<PathBuf> {
    // Tests keep nothing in the home folder: each has a store of its own.
    if cfg!(test) {
        return None;
    }
    Some(dirs::home_dir()?.join(".varp").join(FILE))
}

/// The marks of this computer, read when they are first asked for.
static LEADS: LazyLock<Mutex<Leads>> = LazyLock::new(|| Mutex::new(Leads::open(file())));

fn locked(leads: &Mutex<Leads>) -> MutexGuard<'_, Leads> {
    leads.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since when the conversation `session` of `agent` leads, in milliseconds since 1970; `None`
/// when it does not. Asked for every session each time the sessions are listed: nothing is
/// read for it.
pub(in super::super) fn since(agent: &str, session: &str) -> Option<u64> {
    locked(&LEADS).since(agent, session)
}

/// `agent.do` with `lead` (`leads`) or `unlead`, for the conversation `of`. `typing` says the
/// words to the session, and fails when they cannot be said just now.
///
/// To lead: a conversation that leads already hears nothing more, and the answer has its time,
/// `{"lead": MS, "new": false}`; otherwise the words are said and the mark is made,
/// `{"lead": MS, "new": true}`. To lead no longer: a conversation without a mark hears nothing,
/// `{"was": false}`; otherwise the words are said and the mark is taken away, `{"was": true}`.
/// Words that cannot be said change nothing: the mark stays as it is.
///
/// A conversation that gets no mark (`of` is none) hears the words every time, and the answer
/// is empty.
pub(super) async fn told(
    of: Option<Conversation>,
    leads: bool,
    typing: impl Future<Output = Result<(), OpError>>,
) -> OpResult {
    told_in(&LEADS, of, leads, super::now(), typing).await
}

async fn told_in(
    store: &Mutex<Leads>,
    of: Option<Conversation>,
    leads: bool,
    now: u64,
    typing: impl Future<Output = Result<(), OpError>>,
) -> OpResult {
    let Some(of) = of else {
        typing.await?;
        return Ok(json!({}));
    };
    let since = locked(store).since(&of.agent, &of.session);
    match (leads, since) {
        (true, Some(since)) => return Ok(json!({ "lead": since, "new": false })),
        (false, None) => return Ok(json!({ "was": false })),
        _ => {}
    }
    typing.await?;
    let mut marks = locked(store);
    if !leads {
        marks.unmark(&of);
        return Ok(json!({ "was": true }));
    }
    let (since, new) = marks.mark(&of, now);
    Ok(json!({ "lead": since, "new": new }))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn of(session: &str) -> Conversation {
        Conversation {
            agent: "claude".to_owned(),
            session: session.to_owned(),
        }
    }

    /// A folder for the file, which is not there yet.
    fn kept() -> (tempfile::TempDir, PathBuf) {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("varp").join(FILE);
        (folder, file)
    }

    #[test]
    fn a_mark_is_kept_and_holds_after_a_restart() {
        use std::os::unix::fs::PermissionsExt as _;

        let (_folder, file) = kept();
        let mut leads = Leads::open(Some(file.clone()));
        assert_eq!(leads.since("claude", "fern"), None);
        assert_eq!(leads.mark(&of("fern"), 1_000), (1_000, true));
        assert_eq!(leads.mark(&of("pine"), 2_000), (2_000, true));
        // Again: it keeps its time.
        assert_eq!(leads.mark(&of("fern"), 3_000), (1_000, false));
        assert_eq!(leads.since("claude", "fern"), Some(1_000));
        // The same id of another agent is another conversation.
        assert_eq!(leads.since("codex", "fern"), None);
        // For the owner only, and nothing is left beside it.
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(file.parent().unwrap()), 0o700);
        assert_eq!(
            std::fs::read_dir(file.parent().unwrap()).unwrap().count(),
            1
        );

        // Varp is started again: the file says who leads.
        let mut again = Leads::open(Some(file.clone()));
        assert_eq!(again.since("claude", "fern"), Some(1_000));
        assert_eq!(again.since("claude", "pine"), Some(2_000));
        // One is taken away, and stays away.
        assert!(again.unmark(&of("fern")));
        assert!(!again.unmark(&of("fern")));
        assert_eq!(again.since("claude", "fern"), None);
        let third = Leads::open(Some(file));
        assert_eq!(third.since("claude", "fern"), None);
        assert_eq!(third.since("claude", "pine"), Some(2_000));
    }

    #[test]
    fn with_too_many_the_oldest_goes() {
        let (_folder, file) = kept();
        let mut leads = Leads::open(Some(file.clone()));
        for number in 0..MOST as u64 + 3 {
            leads.mark(&of(&format!("maple-{number}")), 1_000 + number);
        }
        assert_eq!(leads.marks.len(), MOST);
        assert_eq!(leads.since("claude", "maple-2"), None);
        assert_eq!(leads.since("claude", "maple-3"), Some(1_003));
        let newest = format!("maple-{}", MOST + 2);
        assert!(leads.since("claude", &newest).is_some());
        // And a file with more than that is read up to it, the newest.
        let many: Vec<Mark> = (0..MOST as u64 + 10)
            .map(|number| Mark {
                agent: "claude".to_owned(),
                session: format!("ash-{number}"),
                since: number,
            })
            .collect();
        std::fs::write(&file, serde_json::to_vec(&many).unwrap()).unwrap();
        let read = Leads::open(Some(file));
        assert_eq!(read.marks.len(), MOST);
        assert_eq!(read.since("claude", "ash-9"), None);
        assert_eq!(read.since("claude", "ash-10"), Some(10));
    }

    #[test]
    fn a_file_that_cannot_be_read_means_nobody_leads() {
        let (_folder, file) = kept();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        for broken in [
            "",
            "not json",
            "{\"leads\": 1}",
            "[{\"agent\": \"claude\"}]",
        ] {
            std::fs::write(&file, broken).unwrap();
            let leads = Leads::open(Some(file.clone()));
            assert!(leads.marks.is_empty(), "{broken}");
        }
        // The next mark makes it whole again.
        let mut leads = Leads::open(Some(file.clone()));
        assert_eq!(leads.mark(&of("fern"), 5), (5, true));
        assert_eq!(Leads::open(Some(file)).since("claude", "fern"), Some(5));
        // Without a file the marks last as long as the app.
        let mut nowhere = Leads::open(None);
        assert_eq!(nowhere.mark(&of("pine"), 6), (6, true));
        assert_eq!(nowhere.since("claude", "pine"), Some(6));
    }

    /// Says the words, and counts how often.
    async fn says(said: &AtomicUsize) -> Result<(), OpError> {
        said.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn refuses(code: &'static str) -> Result<(), OpError> {
        Err(OpError::new(code, "the agent is not at its prompt"))
    }

    #[tokio::test]
    async fn the_words_are_said_once_and_taken_back_once() {
        let (_folder, file) = kept();
        let store = Mutex::new(Leads::open(Some(file.clone())));
        let said = AtomicUsize::new(0);
        let fern = || Some(of("fern"));

        // Not marked: to lead no longer says nothing.
        let answer = told_in(&store, fern(), false, 10, says(&said)).await;
        assert_eq!(answer.unwrap(), json!({ "was": false }));
        assert_eq!(said.load(Ordering::Relaxed), 0);

        // To lead: said once, however often it is asked.
        let answer = told_in(&store, fern(), true, 20, says(&said)).await;
        assert_eq!(answer.unwrap(), json!({ "lead": 20, "new": true }));
        let answer = told_in(&store, fern(), true, 30, says(&said)).await;
        assert_eq!(answer.unwrap(), json!({ "lead": 20, "new": false }));
        assert_eq!(said.load(Ordering::Relaxed), 1);
        // Another conversation is not a lead for that.
        assert_eq!(locked(&store).since("claude", "pine"), None);

        // The words cannot be said: the mark stays, and the client hears why.
        for code in ["busy", "draft"] {
            let refused = told_in(&store, fern(), false, 40, refuses(code)).await;
            assert_eq!(refused.unwrap_err().code, code);
            assert_eq!(locked(&store).since("claude", "fern"), Some(20));
        }
        // Said: the mark is gone, also after a restart.
        let answer = told_in(&store, fern(), false, 50, says(&said)).await;
        assert_eq!(answer.unwrap(), json!({ "was": true }));
        assert_eq!(said.load(Ordering::Relaxed), 2);
        assert_eq!(locked(&store).since("claude", "fern"), None);
        assert_eq!(Leads::open(Some(file)).since("claude", "fern"), None);

        // Words that cannot be said make no lead.
        let refused = told_in(&store, fern(), true, 60, refuses("busy")).await;
        assert_eq!(refused.unwrap_err().code, "busy");
        assert_eq!(locked(&store).since("claude", "fern"), None);
    }

    #[tokio::test]
    async fn a_conversation_without_an_id_hears_the_words_every_time() {
        let store = Mutex::new(Leads::open(None));
        let said = AtomicUsize::new(0);
        for leads in [true, true, false, false] {
            let answer = told_in(&store, None, leads, 10, says(&said)).await;
            assert_eq!(answer.unwrap(), json!({}));
        }
        assert_eq!(said.load(Ordering::Relaxed), 4);
        assert!(locked(&store).marks.is_empty());
        let refused = told_in(&store, None, true, 10, refuses("draft")).await;
        assert_eq!(refused.unwrap_err().code, "draft");
    }
}
