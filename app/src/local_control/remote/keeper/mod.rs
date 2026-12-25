//! Tools that keep programs running while nobody looks: tmux, GNU screen, dtach and the like, and
//! Claude Code's own supervisor of background sessions. The program in a pane is only a client of
//! such a tool; what it shows runs below a server.
//!
//! What a pane shows is therefore what runs below its shell or, where a keeper's client runs
//! there, what runs in the window that client shows, and so on inwards (`Look::find`). Whoever
//! looks for something in a pane, be it a session of Claude Code, a Codex or a connection to
//! another computer, looks there. A keeper only says which process is the first one of the window
//! in view, and what is typed to get back into the session.
//!
//! What the system knows is looked up without the tool (`system`). The tool itself is asked only
//! where one client can show one of several windows. Nothing here writes to a terminal, attaches,
//! or waits for long. Where it is not certain what is in view, the answer is that nothing is
//! known, never a guess: what a phone types goes there.

mod jobs;
pub(super) mod memory;
pub(super) mod screen;
mod single;
mod system;
mod tmux;
mod zellij;

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use self::system::{Ask, Here, Open, Process, System};
use super::sessions::{self, Processes, Record};

/// A session that goes on without the pane that shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    /// The keeper's name.
    pub by: &'static str,
    /// The session's name there.
    pub name: String,
    /// Typed at the pane's own prompt, this leads back into it.
    pub back: String,
    /// Who runs it: a session is gone with its server, whatever has its name later.
    pub server: Option<u32>,
}

impl Kept {
    /// The way back that leaves another terminal in the session, where `back` takes it along: what
    /// Varp typed up to 1.0.15.
    pub fn beside(&self) -> String {
        let (along, beside) = match self.by {
            "tmux" => (" attach -d ", " attach "),
            "screen" => (" -d -r ", " -x "),
            _ => return self.back.clone(),
        };
        self.back.replacen(along, beside, 1)
    }

    /// Two of one name are told apart by their servers. Claude Code's have a number of their own,
    /// which stands in the way back.
    pub fn id(&self) -> String {
        match self.server {
            Some(server) => format!("{server}/{}", self.name),
            None => self.back.clone(),
        }
    }

    pub fn is(&self, other: &Self) -> bool {
        self.by == other.by && self.id() == other.id()
    }
}

/// What a client shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct View {
    pub kept: Kept,
    shows: Shows,
    /// The title the program in view gave, where the keeper tells it.
    title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Shows {
    /// The window whose first process this is.
    Window(u32),
    /// One of these. Which one is asked only when it matters (`Keeper::which`).
    OneOf(Vec<u32>),
    /// A list, or a window in which nothing runs.
    Nothing,
}

/// A keeper's program that draws on the terminal of a pane, or of a window inside one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Client {
    pub pid: u32,
    /// `ttys003`, `pts/3`.
    terminal: String,
    /// Its command line, as `ps` shows it.
    args: Arc<str>,
    /// What is on the screen of that terminal.
    seen: Seen,
}

/// What is on a screen, as far as it helps to tell what it shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Seen {
    pub title: String,
    /// The name in the border of Claude Code's prompt.
    pub named: Option<String>,
}

impl Seen {
    pub(super) fn on(title: &str, rows: &[String]) -> Self {
        Self {
            title: title.to_owned(),
            named: sessions::name_on_screen(rows),
        }
    }
}

trait Keeper: Sync {
    /// Its name, for people and for clients (`kept.by`).
    fn name(&self) -> &'static str;
    /// What its programs are called.
    fn programs(&self) -> &[&'static str];
    /// Whether a process of that name is a server. One has no terminal, whatever it is called.
    fn is_server(&self, pid: u32, look: &Look) -> bool {
        look.terminal(pid).is_none()
    }
    /// What the client shows now. `None`: no session (`tmux ls`), or its server is gone or silent.
    fn view(&self, client: &Client, look: &Look) -> Option<View>;
    /// The window in view, one of `windows`, where `view` said one of several.
    fn which(&self, _client: &Client, _view: &View, _windows: &[u32], _look: &Look) -> Option<u32> {
        None
    }
    /// The sessions of one of its servers.
    fn sessions(&self, server: u32, look: &Look) -> Vec<Kept>;
    /// What to type in place of a command (its words after the program's name) that would lead
    /// somewhere else than into `kept`: one that makes a new session each time, or takes the one
    /// that was used last. `None` for one that is right as it is.
    fn instead(&self, words: &[&str], kept: &Kept) -> Option<String>;
    /// Whether a client can be taken off its terminal while the session goes on, and by what.
    fn can_be_left(&self) -> bool {
        false
    }
    fn leave(&self, _client: &Client, _view: &View, _look: &Look) -> Option<Ask> {
        None
    }
    /// What has to be written to its client before it can be asked to `leave`, where the client
    /// reads keys in the kitty protocol. The program inside gets nothing of it.
    fn before_leaving(&self) -> Option<&'static str> {
        None
    }
}

/// No program stands twice.
static KEEPERS: &[&dyn Keeper] = &[
    &tmux::Tmux,
    &screen::Screen,
    &zellij::Zellij,
    &jobs::Jobs,
    &single::DTACH,
    &single::ABDUCO,
    &single::ZMX,
    &single::ATCH,
    &single::BOO,
];

/// The keeper whose program that is: a path, or a name alone.
fn keeper_called(program: &str) -> Option<&'static dyn Keeper> {
    let name = file_name(program);
    let by_name = |keeper: &&'static dyn Keeper| keeper.programs().contains(&name);
    KEEPERS.iter().copied().find(by_name)
}

fn can_be_left(by: &str) -> bool {
    let mut keepers = KEEPERS.iter();
    keepers.any(|keeper| keeper.name() == by && keeper.can_be_left())
}

/// On Linux tmux calls itself "tmux: client".
fn file_name(program: &str) -> &str {
    let name = program.rsplit('/').next().unwrap_or(program);
    name.split(':').next().unwrap_or(name)
}

/// A client and what it shows: one step on the way from a pane to what is found.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Step {
    pub client: Client,
    pub view: View,
}

/// The way from a pane to something in it, the pane's own keeper first. Empty when it runs in the
/// pane itself.
pub(super) type Way = Vec<Arc<Step>>;

/// The title of the innermost window on the way that has one of its own.
pub(super) fn title_on(way: &Way) -> Option<&str> {
    way.iter().rev().find_map(|step| step.view.title.as_deref())
}

/// Keepers inside each other are followed this far.
const DEEPEST: usize = 4;

/// For this long the sessions that a server has are not asked for again, also in the looks after
/// this one: they hardly change, looks are made every few seconds, and every server there is
/// would be asked each time.
const SESSIONS_STAND_FOR: Duration = Duration::from_secs(15);

/// What runs below a process on one terminal.
#[derive(Debug)]
pub(super) struct Place {
    root: u32,
    inside: HashSet<u32>,
}

impl Place {
    pub(super) fn has(&self, pid: u32) -> bool {
        self.inside.contains(&pid)
    }
}

/// One look at what runs, for however many panes: whatever is asked is asked once.
pub(crate) struct Look {
    pub(super) processes: Processes,
    /// Claude Code's records, also of sessions that have ended.
    pub(super) records: Vec<Record>,
    /// The processes that are attached to one of Claude Code's background sessions.
    attached: HashSet<u32>,
    terminals: HashMap<u32, String>,
    children: HashMap<u32, Vec<u32>>,
    /// In front on their terminal, and stopped (Control-Z).
    in_front: HashSet<u32>,
    stopped: HashSet<u32>,
    system: Box<dyn System>,
    args: RefCell<HashMap<u32, Option<Arc<str>>>>,
    open: RefCell<HashMap<u32, Arc<Vec<Open>>>>,
    answers: RefCell<HashMap<Ask, Option<String>>>,
    steps: RefCell<HashMap<u32, Option<Arc<Step>>>>,
}

impl Look {
    /// At this computer. Not for the app's own thread. `None` when it cannot be told what runs:
    /// then what was known before stands.
    pub(crate) fn here() -> Option<Self> {
        let mut look = Self::of(Here::processes()?, Box::new(Here));
        if let Some(home) = dirs::home_dir() {
            look.records = sessions::records(&home, &look.processes);
            look.attached = jobs::attached(&sessions::folders(&home));
        }
        Some(look)
    }

    fn of(all: Vec<Process>, system: Box<dyn System>) -> Self {
        let mut look = Self {
            processes: Processes::new(),
            records: Vec::new(),
            attached: HashSet::new(),
            terminals: HashMap::new(),
            children: HashMap::new(),
            in_front: HashSet::new(),
            stopped: HashSet::new(),
            system,
            args: RefCell::default(),
            open: RefCell::default(),
            answers: RefCell::default(),
            steps: RefCell::default(),
        };
        for process in all {
            let Process {
                pid,
                parent,
                state,
                terminal,
                program,
            } = process;
            look.processes.insert(pid, (parent, program));
            look.children.entry(parent).or_default().push(pid);
            look.terminals
                .extend(terminal.map(|terminal| (pid, terminal)));
            if state.contains('+') {
                look.in_front.insert(pid);
            }
            if state.starts_with('T') {
                look.stopped.insert(pid);
            }
        }
        look
    }

    #[cfg(test)]
    pub(super) fn with_args(self, args: &[(u32, &str)]) -> Self {
        let one = |(pid, args): &(u32, &str)| (*pid, Some((*args).into()));
        self.args.borrow_mut().extend(args.iter().map(one));
        self
    }

    /// For tests: what runs, as `ps` would say it, on a computer that says nothing else.
    #[cfg(test)]
    pub(super) fn written(listing: &str, records: Vec<Record>) -> Self {
        let mut look = Self::of(
            tests::processes(listing),
            Box::new(tests::Written::default()),
        );
        look.records = records;
        look
    }

    pub(super) fn is_program(&self, pid: u32, names: &[&str]) -> bool {
        self.processes
            .get(&pid)
            .is_some_and(|(_, program)| names.contains(&file_name(program)))
    }

    /// Its command line.
    pub(super) fn args(&self, pid: u32) -> Option<Arc<str>> {
        if let Some(known) = self.args.borrow().get(&pid) {
            return known.clone();
        }
        let args = self.system.args(pid).map(Arc::from);
        self.args.borrow_mut().insert(pid, args.clone());
        args
    }

    fn terminal(&self, pid: u32) -> Option<&str> {
        self.terminals.get(&pid).map(String::as_str)
    }

    fn children(&self, pid: u32) -> &[u32] {
        self.children
            .get(&pid)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// What runs at and below `root`, a place for each terminal, that of `root` first. What has
    /// no terminal is in none, and is only gone through: it works for the program above it, or
    /// opened a terminal of its own (an editor's). Not so a keeper's server: that may be the child
    /// of the client that started it, with everybody's sessions below. What was stopped is not in
    /// view.
    fn places(&self, root: u32) -> Vec<Place> {
        let mut found: BTreeMap<&str, HashSet<u32>> = BTreeMap::new();
        let mut queue = vec![root];
        let mut seen = HashSet::from([root]);
        let own = self.terminal(root).unwrap_or_default();
        while let Some(pid) = queue.pop() {
            let terminal = self.terminal(pid).or((pid == root).then_some(own));
            if let Some(terminal) = terminal {
                found.entry(terminal).or_default().insert(pid);
            }
            for child in self.children(pid) {
                let shut = self.stopped.contains(child) || self.is_server(*child);
                if !shut && seen.insert(*child) {
                    queue.push(*child);
                }
            }
        }
        let first = found.remove(own).unwrap_or_default();
        std::iter::once(first)
            .chain(found.into_values())
            .map(|inside| Place { root, inside })
            .collect()
    }

    /// Whether that is the server of a keeper.
    fn is_server(&self, pid: u32) -> bool {
        let program = self
            .processes
            .get(&pid)
            .map(|(_, program)| program.as_str());
        program
            .and_then(keeper_called)
            .is_some_and(|keeper| keeper.is_server(pid, self))
    }

    /// The processes above `pid`, up to `root` and with it.
    pub(super) fn above(&self, pid: u32, root: u32) -> impl Iterator<Item = u32> + '_ {
        let mut at = pid;
        let mut left = self.processes.len();
        std::iter::from_fn(move || {
            if at == root || left == 0 {
                return None;
            }
            left -= 1;
            at = self.processes.get(&at)?.0;
            Some(at)
        })
    }

    /// How a person looks for the program they type into: the one in front, then the outermost,
    /// as it may have started others.
    pub(super) fn first(&self, pid: u32, place: &Place) -> (bool, usize, u32) {
        let depth = self.above(pid, place.root).count();
        (!self.in_front.contains(&pid), depth, pid)
    }

    /// The program somebody types into, of those that `wanted` takes.
    pub(super) fn program_in(&self, place: &Place, wanted: impl Fn(u32) -> bool) -> Option<u32> {
        let all = place.inside.iter().copied().filter(|pid| wanted(*pid));
        all.min_by_key(|pid| self.first(*pid, place))
    }

    /// Whether another program of `names` has started `pid`, below the root of the place.
    pub(super) fn is_of(&self, pid: u32, names: &[&str], place: &Place) -> bool {
        self.above(pid, place.root)
            .any(|at| self.is_program(at, names))
    }

    /// What a tool answers, asked once in a look.
    fn ask(&self, ask: Ask) -> Option<String> {
        if let Some(known) = self.answers.borrow().get(&ask) {
            return known.clone();
        }
        let answer = self.system.ask(&ask);
        self.answers.borrow_mut().insert(ask, answer.clone());
        answer
    }

    /// As [`Self::ask`], for a list of sessions: see [`SESSIONS_STAND_FOR`].
    fn ask_now_and_then(&self, ask: Ask) -> Option<String> {
        let said = self.system.said(&ask, SESSIONS_STAND_FOR);
        said.or_else(|| self.ask(ask))
    }

    fn open_files(&self, pid: u32) -> Arc<Vec<Open>> {
        self.open
            .borrow_mut()
            .entry(pid)
            .or_insert_with(|| Arc::new(self.system.open_files(pid)))
            .clone()
    }

    fn servers(&self, keeper: &dyn Keeper) -> Vec<u32> {
        let mut found: Vec<u32> = self
            .processes
            .keys()
            .copied()
            .filter(|pid| self.is_program(*pid, keeper.programs()) && keeper.is_server(*pid, self))
            .collect();
        found.sort_unstable();
        found
    }

    /// The server of a client: the one at the other end of its socket, or that has its terminal
    /// open.
    fn server_of(&self, keeper: &dyn Keeper, client: &Client) -> Option<u32> {
        let own = self.open_files(client.pid);
        let device = self.system.device(&client.terminal);
        let servers = self.servers(keeper);
        let by = |fits: &dyn Fn(&Open) -> bool| {
            let fitting = |server: &&u32| self.open_files(**server).iter().any(fits);
            servers.iter().find(fitting).copied()
        };
        // The client that started a server may talk to it over a pair of sockets without a path:
        // their numbers tell. A path may be bound anew by another server, so it comes second.
        by(&|open| match open {
            Open::Device(number) => Some(*number) == device,
            Open::Socket { own: number, .. } => own
                .iter()
                .any(|mine| matches!(mine, Open::Socket { peer, .. } if peer == number)),
            Open::Pipe(_) => false,
        })
        .or_else(|| {
            by(&|open| match open {
                Open::Socket { bound, .. } if !bound.is_empty() => own
                    .iter()
                    .any(|mine| matches!(mine, Open::Socket { there, .. } if there == bound)),
                _ => false,
            })
        })
    }

    /// Where a server is reached.
    fn address_of(&self, server: u32) -> Option<PathBuf> {
        self.open_files(server).iter().find_map(|open| match open {
            Open::Socket { peer: 0, bound, .. } if !bound.is_empty() => Some(PathBuf::from(bound)),
            Open::Pipe(path) => Some(path.clone()),
            _ => None,
        })
    }

    /// The keepers' clients in a place, one in front first.
    fn clients_in(&self, place: &Place, seen: &Seen) -> Vec<(&'static dyn Keeper, Client)> {
        let mut inside: Vec<u32> = place.inside.iter().copied().collect();
        inside.sort_unstable_by_key(|pid| (!self.in_front.contains(pid), *pid));
        let client = |pid: u32| {
            let keeper = keeper_called(&self.processes.get(&pid)?.1)?;
            let client = Client {
                pid,
                terminal: self.terminal(pid)?.to_owned(),
                args: self.args(pid)?,
                seen: seen.clone(),
            };
            Some((keeper, client))
        };
        inside.into_iter().filter_map(client).collect()
    }

    fn step(&self, keeper: &dyn Keeper, client: Client) -> Option<Arc<Step>> {
        if let Some(known) = self.steps.borrow().get(&client.pid) {
            return known.clone();
        }
        let pid = client.pid;
        let view = keeper.view(&client, self);
        let step = view.map(|view| Arc::new(Step { client, view }));
        self.steps.borrow_mut().insert(pid, step.clone());
        step
    }

    /// What `find` finds in what the pane with this shell shows, and the way there. Where one of
    /// several is in view, the one that the screen names is it (`named`); otherwise the keeper is
    /// asked, and only when there is something to find in one of its windows.
    pub(super) fn find<T>(
        &self,
        shell: u32,
        seen: &Seen,
        find: impl Fn(&Place) -> Option<T>,
        named: impl Fn(&T) -> bool,
    ) -> Option<(T, Way)> {
        self.find_below(shell, seen, &find, &named, DEEPEST)
    }

    fn find_below<T>(
        &self,
        root: u32,
        seen: &Seen,
        find: &impl Fn(&Place) -> Option<T>,
        named: &impl Fn(&T) -> bool,
        left: usize,
    ) -> Option<(T, Way)> {
        let mut places = self.places(root).into_iter();
        let own = places.next()?;
        if let Some(found) = self.find_in(&own, seen, find, named, left) {
            return Some(found);
        }
        // Another terminal inside: of a program that records or passes on, or of one that shows
        // several and does not say which.
        let mut all: Vec<(T, Way)> = places
            .filter_map(|place| self.find_in(&place, seen, find, named, left))
            .collect();
        match all.len() {
            0 | 1 => all.pop(),
            _ => only(&all, named).map(|at| all.swap_remove(at)),
        }
    }

    fn find_in<T>(
        &self,
        place: &Place,
        seen: &Seen,
        find: &impl Fn(&Place) -> Option<T>,
        named: &impl Fn(&T) -> bool,
        left: usize,
    ) -> Option<(T, Way)> {
        if let Some(found) = find(place) {
            return Some((found, Way::new()));
        }
        if left == 0 {
            return None;
        }
        self.clients_in(place, seen)
            .into_iter()
            .find_map(|(keeper, client)| {
                let step = self.step(keeper, client)?;
                let inner = Seen {
                    title: step
                        .view
                        .title
                        .clone()
                        .unwrap_or_else(|| seen.title.clone()),
                    named: seen.named.clone(),
                };
                let below = |window: u32| self.find_below(window, &inner, find, named, left - 1);
                let (found, mut way) = match &step.view.shows {
                    Shows::Nothing => None,
                    Shows::Window(window) => below(*window),
                    Shows::OneOf(windows) => {
                        let (windows, mut all): (Vec<u32>, Vec<(T, Way)>) = windows
                            .iter()
                            .filter_map(|window| Some((*window, below(*window)?)))
                            .unzip();
                        let at = only(&all, named).or_else(|| {
                            let asked = || keeper.which(&step.client, &step.view, &windows, self);
                            let shown = (!all.is_empty()).then(asked)??;
                            windows.iter().position(|window| *window == shown)
                        });
                        at.map(|at| all.swap_remove(at))
                    }
                }?;
                way.insert(0, step);
                Some((found, way))
            })
    }

    /// The keepers' clients that draw on the pane with this shell.
    fn clients_of(&self, shell: u32, seen: &Seen) -> Vec<(&'static dyn Keeper, Client)> {
        let places = self.places(shell);
        let inner = match places.as_slice() {
            [_, only] => Some(only),
            _ => None,
        };
        let places = places.first().into_iter().chain(inner);
        places
            .flat_map(|place| self.clients_in(place, seen))
            .collect()
    }

    /// The keeper's session that the pane with this shell is in.
    pub(super) fn kept_in(&self, shell: u32, seen: &Seen) -> Option<Kept> {
        let mut clients = self.clients_of(shell, seen).into_iter();
        clients.find_map(|(keeper, client)| Some(self.step(keeper, client)?.view.kept.clone()))
    }

    /// The keeper whose client is in that pane without its being known what it shows: its server
    /// is slow. (A `claude` is mostly no client at all.)
    pub(super) fn silent_in(&self, shell: u32, seen: &Seen) -> Option<&'static str> {
        let mut clients = self.clients_of(shell, seen).into_iter();
        clients
            .find(|(keeper, client)| {
                keeper.name() != jobs::NAME && self.step(*keeper, client.clone()).is_none()
            })
            .map(|(keeper, _)| keeper.name())
    }

    /// Whether `pid` runs in a keeper's session: it goes on when no pane shows it.
    pub(super) fn is_kept(&self, pid: u32) -> bool {
        self.above(pid, 0).any(|at| self.is_server(at))
    }

    /// Every keeper's session on this computer.
    pub(super) fn sessions(&self) -> Vec<Kept> {
        KEEPERS
            .iter()
            .flat_map(|keeper| {
                let servers = self.servers(*keeper).into_iter();
                servers.flat_map(|server| keeper.sessions(server, self))
            })
            .collect()
    }

    /// Asks the keeper to take its client in the pane with this shell off its terminal; the session
    /// goes on. The client's process, which ends when it has left. `None` when that cannot be asked.
    pub(super) fn leave(&self, shell: u32, seen: &Seen) -> Option<u32> {
        let clients = self.clients_of(shell, seen).into_iter();
        clients
            .filter_map(|(keeper, client)| {
                let step = self.step(keeper, client)?;
                let ask = keeper.leave(&step.client, &step.view, self)?;
                self.system.ask(&ask).map(|_| step.client.pid)
            })
            .next()
    }

    /// See `Keeper::before_leaving`.
    pub(super) fn before_leaving(&self, shell: u32, seen: &Seen) -> Option<&'static str> {
        let (keeper, _) = self.clients_of(shell, seen).into_iter().next()?;
        keeper.before_leaving()
    }

    pub(super) fn runs(&self, pid: u32) -> bool {
        self.processes.contains_key(&pid)
    }

    /// How long ago somebody typed into a keeper's client that does not run below the process
    /// `app`: at another computer, or in another terminal of this one.
    pub(super) fn typed_elsewhere(&self, app: u32) -> Option<std::time::Duration> {
        let is_client = |pid: &u32| {
            // Claude Code runs in any terminal, also one that nobody keeps.
            let keeper = keeper_called(&self.processes[pid].1);
            keeper.is_some_and(|keeper| keeper.name() != jobs::NAME)
                && !self.above(*pid, app).any(|at| at == app)
                && !self.is_kept(*pid)
        };
        let clients = self.processes.keys().filter(|pid| is_client(pid));
        let terminals: HashSet<&str> = clients.filter_map(|pid| self.terminal(*pid)).collect();
        let last = terminals
            .into_iter()
            .filter_map(|terminal| self.system.typed_at(terminal))
            .max()?;
        let ago = self.system.now().saturating_sub(last);
        Some(std::time::Duration::from_nanos(u64::try_from(ago).ok()?))
    }
}

/// The one of several that the screen names, when it is one.
fn only<T>(all: &[(T, Way)], named: &impl Fn(&T) -> bool) -> Option<usize> {
    let mut said = (0..all.len()).filter(|at| named(&all[*at].0));
    match (said.next(), said.next()) {
        (Some(at), None) => Some(at),
        _ => None,
    }
}

/// What is typed to be in the session `kept` again, where `command` led into it. A command of
/// somebody's own (`work api`), and one that names the session, is right as it is.
pub(super) fn way_back(command: &str, kept: &Kept) -> String {
    // The old line of Varp itself.
    if command == kept.beside() {
        return kept.back.clone();
    }
    let words: Vec<&str> = command.split_whitespace().collect();
    let (values, words) = words.split_at(values_before(&words));
    let simple = !command.contains([';', '&', '|', '(', '`', '$', '<', '>', '\n']);
    if !simple {
        // Several commands: going back is no reason to run the others again. (`cd api && tmux`)
        let mut starts = words
            .iter()
            .enumerate()
            .filter(|(at, _)| *at == 0 || words[at - 1].ends_with([';', '&', '|']));
        let is_its = |(_, word): (usize, &&str)| {
            keeper_called(word).is_some_and(|keeper| keeper.name() == kept.by)
        };
        return match starts.any(is_its) {
            true => kept.back.clone(),
            false => command.to_owned(),
        };
    }
    let own = words.split_first();
    let instead = own.and_then(|(program, words)| {
        let keeper = keeper_called(program).filter(|keeper| keeper.name() == kept.by)?;
        keeper.instead(words, kept)
    });
    let Some(instead) = instead else {
        return command.to_owned();
    };
    // Of a secret among the values it is only known here that there is one.
    let known = values.iter().copied().filter(|value| !value.contains("**"));
    known
        .chain([instead.as_str()])
        .collect::<Vec<_>>()
        .join(" ")
}

/// Whether a command of a keeper leads into another session each time it is typed.
pub(super) fn leads_elsewhere(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let Some((program, words)) = words[values_before(&words)..].split_first() else {
        return false;
    };
    let any = Kept {
        by: "",
        name: String::new(),
        back: String::new(),
        server: None,
    };
    keeper_called(program).is_some_and(|keeper| keeper.instead(words, &any).is_some())
}

/// Whether a command starts one of the keepers itself.
pub(super) fn is_keepers(command: &str) -> bool {
    let words: Vec<&str> = command.split_whitespace().collect();
    let program = words.get(values_before(&words));
    program.is_some_and(|program| keeper_called(program).is_some())
}

/// How many words stand in front of the program: `NAME=value`, and `command`.
fn values_before(words: &[&str]) -> usize {
    let is_value = |word: &&&str| {
        if **word == "command" {
            return true;
        }
        let name = word.split_once('=').map(|(name, _)| name);
        name.is_some_and(|name| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    words.iter().take_while(is_value).count()
}

/// A word for a shell.
fn quoted(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-/:@+,".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The program as it was typed, as one word for a shell: a process names itself as it likes.
fn typed(client: &Client) -> String {
    quoted(client.args.split_whitespace().next().unwrap_or_default())
}

/// The program that a server was started from, as somebody types it: by its name where that is
/// the one they get.
fn called(server: u32, name: &'static str, look: &Look) -> String {
    let real = |path: PathBuf| path.canonicalize().unwrap_or(path);
    let Some(path) = look.system.program(server).map(real) else {
        return name.to_owned();
    };
    match look.system.installed(name).map(real) == Some(path.clone()) {
        true => name.to_owned(),
        false => quoted(&path.to_string_lossy()),
    }
}

/// A look is made off the app's own thread, and what was found by it goes back there.
const _: fn() = || {
    fn goes_between_threads<T: Send>() {}
    goes_between_threads::<Look>();
};

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
