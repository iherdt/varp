//! What a computer says about its processes: this one, or a test.
//!
//! What the system itself knows (which files and sockets a process has open, who is at the other
//! end) is looked up without any tool, and none can notice. A tool is asked with a limit: one that
//! hangs holds nothing up.

use std::io::Read as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod own;
#[cfg(target_os = "macos")]
#[path = "mac.rs"]
mod own;

/// An open file of a process, as far as it says who is at the other end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Open {
    /// A Unix socket: its number and that of the other end (0: none), the path it is bound to and
    /// the one the other end is bound to.
    Socket {
        own: u64,
        peer: u64,
        bound: String,
        there: String,
    },
    /// A terminal, by the number of its device.
    Device(u64),
    /// A named pipe: what Apple's screen listens on.
    Pipe(PathBuf),
}

/// A question to a tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Ask {
    /// Whom it is for: while one question waits for them, no other is asked.
    pub whom: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(&'static str, String)>,
    /// The terminal it comes from, by which screen picks the client. It is opened, and nothing is
    /// read from it or written to it.
    pub from: Option<String>,
}

pub(super) trait System: Send {
    /// The command line of a process.
    fn args(&self, pid: u32) -> Option<String>;
    fn open_files(&self, pid: u32) -> Vec<Open>;
    /// The number of a terminal's device.
    fn device(&self, terminal: &str) -> Option<u64>;
    /// When something was last read from a terminal, in nanoseconds since 1970: when somebody
    /// typed there. (Linux moves it every 8 s at most.)
    fn typed_at(&self, terminal: &str) -> Option<u128>;
    fn now(&self) -> u128;
    /// The file a process was started from: a server is asked by its own version of a tool.
    fn program(&self, pid: u32) -> Option<PathBuf>;
    /// Where a program is that was started by its name alone.
    fn installed(&self, name: &str) -> Option<PathBuf>;
    /// A small text file.
    fn read(&self, file: &Path) -> Option<String>;
    /// What is in a folder.
    fn names(&self, folder: &Path) -> Vec<String>;
    /// The value of a variable in the environment of a process. Empty when it is not told: a Mac
    /// does not say it for its own programs.
    fn variable(&self, pid: u32, name: &str) -> Option<String>;
    /// What a tool answers. `None` when it fails or does not answer.
    fn ask(&self, ask: &Ask) -> Option<String>;
    /// What it answered to that question last, in this look or an earlier one, when that is less
    /// than `within` ago.
    fn said(&self, ask: &Ask, within: Duration) -> Option<String>;
}

/// Where package managers and the system put programs. An app does not have the person's own
/// search path.
const PLACES: [&str; 5] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/opt/local/bin",
    "/usr/bin",
    "/bin",
];

/// A busy computer takes its time. One that has not answered by then may be stopped.
const ANSWERS_WITHIN: Duration = Duration::from_secs(3);
/// While a tool is silent, what it said last stands for it this long: a slow moment must not make
/// all tabs lose their sessions at once.
const STANDS_FOR: Duration = Duration::from_secs(120);

/// The last answers, and who has not answered yet: the mark is taken away by the one who still
/// waits, once there is an answer or the server has ended.
static SAID: Mutex<Vec<(Ask, Instant, String)>> = Mutex::new(Vec::new());
static SILENT: Mutex<Vec<(String, Arc<AtomicBool>)>> = Mutex::new(Vec::new());

fn locked<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

/// This computer.
pub(super) struct Here;

impl Here {
    /// Every process: its number, its parent's, its state, its terminal and its program. `None`
    /// when that is not known, which is not the same as nothing running.
    pub fn processes() -> Option<Vec<Process>> {
        let mut ps = Command::new("/bin/ps");
        ps.args(listed());
        let listing = printed(ps, Duration::from_secs(20)).ok()?;
        let all: Vec<Process> = listing.lines().filter_map(Process::read).collect();
        let own = std::process::id();
        all.iter().any(|process| process.pid == own).then_some(all)
    }

    fn command(ask: &Ask) -> Option<Command> {
        let mut command = Command::new(&ask.program);
        // Not taken for a program inside the session that it asks about.
        command
            .args(&ask.args)
            .env_remove("TMUX")
            .env_remove("STY")
            .envs(ask.env.iter().map(|(name, value)| (*name, value)));
        command.stdin(match &ask.from {
            Some(terminal) => std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
                .open(Path::new("/dev").join(terminal))
                .ok()?
                .into(),
            None => Stdio::null(),
        });
        Some(command)
    }
}

/// What `ps` is called with to list every process: each column in an `-o` of its own, without a
/// heading. The procps of Linux reads `-o pid=,ppid=` as one column, the process id under the
/// heading ",ppid=", so the columns are never joined with commas.
pub(super) fn listing_args(columns: &[&'static str]) -> Vec<&'static str> {
    let mut args = vec!["-ax"];
    for column in columns {
        args.extend(["-o", *column]);
    }
    args
}

/// What this computer's `ps` is called with.
pub(super) fn listed() -> Vec<&'static str> {
    listing_args(&own::LISTED)
}

/// A process as `ps` lists it.
#[derive(Debug, PartialEq)]
pub(super) struct Process {
    pub pid: u32,
    pub parent: u32,
    pub state: String,
    pub terminal: Option<String>,
    pub program: String,
}

impl Process {
    pub fn read(line: &str) -> Option<Self> {
        let mut rest = line.trim_start();
        let mut word = || {
            let (word, after) = rest.split_once(char::is_whitespace)?;
            rest = after.trim_start();
            Some(word)
        };
        Some(Self {
            pid: word()?.parse().ok()?,
            parent: word()?.parse().ok()?,
            state: word()?.to_owned(),
            terminal: own::terminal(word()?),
            program: rest.trim().to_owned(),
        })
    }
}

impl System for Here {
    fn args(&self, pid: u32) -> Option<String> {
        own::args(pid).or_else(|| {
            // Another user's: `ps` may ask for that.
            let mut ps = Command::new("/bin/ps");
            ps.args(["-wwo", "args=", "-p", &pid.to_string()]);
            let line = printed(ps, ANSWERS_WITHIN).ok()?;
            Some(line.trim().to_owned()).filter(|line| !line.is_empty())
        })
    }

    fn open_files(&self, pid: u32) -> Vec<Open> {
        own::open_files(pid)
    }

    fn device(&self, terminal: &str) -> Option<u64> {
        let found = std::fs::metadata(Path::new("/dev").join(terminal)).ok()?;
        Some(own::device(found.rdev()))
    }

    fn typed_at(&self, terminal: &str) -> Option<u128> {
        let found = std::fs::metadata(Path::new("/dev").join(terminal)).ok()?;
        let since = Duration::new(
            u64::try_from(found.atime()).ok()?,
            u32::try_from(found.atime_nsec()).ok()?,
        );
        Some(since.as_nanos())
    }

    fn now(&self) -> u128 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        now.map(|now| now.as_nanos()).unwrap_or_default()
    }

    fn program(&self, pid: u32) -> Option<PathBuf> {
        own::program(pid)
    }

    fn installed(&self, name: &str) -> Option<PathBuf> {
        PLACES
            .iter()
            .map(|place| Path::new(place).join(name))
            .find(|path| path.is_file())
    }

    fn read(&self, file: &Path) -> Option<String> {
        std::fs::read_to_string(file).ok()
    }

    fn names(&self, folder: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
        entries
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect()
    }

    fn variable(&self, pid: u32, name: &str) -> Option<String> {
        own::variable(pid, name)
    }

    fn ask(&self, ask: &Ask) -> Option<String> {
        let said_last = || {
            let said = locked(&SAID);
            let last = said.iter().find(|(asked, _, _)| asked == ask);
            last.map(|(_, _, answer)| answer.clone())
        };
        locked(&SAID).retain(|(_, at, _)| at.elapsed() < STANDS_FOR);
        {
            let mut silent = locked(&SILENT);
            silent.retain(|(_, waits)| waits.load(Ordering::Acquire));
            if silent.iter().any(|(whom, _)| *whom == ask.whom) {
                drop(silent);
                return said_last();
            }
        }
        match printed(Self::command(ask)?, ANSWERS_WITHIN) {
            Ok(answer) => {
                let mut said = locked(&SAID);
                said.retain(|(asked, _, _)| asked != ask);
                said.push((ask.clone(), Instant::now(), answer.clone()));
                Some(answer)
            }
            Err(Not::Done) => None,
            Err(Not::Yet(waits)) => {
                locked(&SILENT).push((ask.whom.clone(), waits));
                said_last()
            }
        }
    }

    fn said(&self, ask: &Ask, within: Duration) -> Option<String> {
        let said = locked(&SAID);
        let mut said = said.iter();
        let last = said.find(|(asked, at, _)| asked == ask && at.elapsed() < within);
        last.map(|(_, _, answer)| answer.clone())
    }
}

/// Why there is no answer.
pub(super) enum Not {
    /// The program failed.
    Done,
    /// It still waits, for as long as this is true.
    Yet(Arc<AtomicBool>),
}

/// What a program prints. One that has not ended within `limit` is left to itself: screen tells
/// everybody on their screens when the one who asked is gone before it answers.
pub(super) fn printed(mut command: Command, limit: Duration) -> Result<String, Not> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Not::Done)?;
    let mut out = child.stdout.take().ok_or(Not::Done)?;
    let waits = Arc::new(AtomicBool::new(true));
    let (done, whole) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("ask-a-tool".into())
        .spawn({
            let waits = waits.clone();
            move || {
                let mut all = Vec::new();
                let read = out.read_to_end(&mut all).is_ok();
                let ended = child.wait().is_ok_and(|status| status.success());
                waits.store(false, Ordering::Release);
                let _ = done.send((read && ended).then_some(all));
            }
        });
    reader.map_err(|_| Not::Done)?;
    match whole.recv_timeout(limit) {
        Ok(Some(all)) => Ok(String::from_utf8_lossy(&all).into_owned()),
        Err(mpsc::RecvTimeoutError::Timeout) => Err(Not::Yet(waits)),
        _ => Err(Not::Done),
    }
}

/// A shell script on one line, with what it needs filled in. Each value stands between double
/// quotes in it; `None` when one could end them.
pub(super) fn script(template: &str, values: &[(&str, &str)]) -> Option<String> {
    let fits = |value: &str| {
        !value
            .chars()
            .any(|c| "\"\\$`".contains(c) || c.is_control())
    };
    if !values.iter().all(|(_, value)| fits(value)) {
        return None;
    }
    let lines = template
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let line = lines.collect::<Vec<_>>().join(" ");
    let filled = |script: String, (key, value): &(&str, &str)| script.replace(key, value);
    Some(values.iter().fold(line, filled))
}
