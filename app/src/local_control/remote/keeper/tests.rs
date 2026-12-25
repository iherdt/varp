use std::path::Path;
use std::sync::Mutex;

use super::system::{Ask, Here, Open, Process, System};
use super::*;

/// A computer as it was written down.
#[derive(Default, Clone)]
pub(super) struct Written {
    args: Vec<(u32, &'static str)>,
    open: Vec<(u32, Open)>,
    devices: Vec<(&'static str, u64)>,
    /// What a question that holds these words is answered with; the second word is the terminal
    /// it has to come from.
    answers: Vec<(&'static str, Option<&'static str>, &'static str)>,
    names: Vec<&'static str>,
    asked: Arc<Mutex<Vec<Ask>>>,
    /// How long ago that was.
    since: Duration,
}

impl Written {
    fn answer(&self, ask: &Ask) -> Option<String> {
        let line = ask.args.join(" ");
        let fits = |(words, from, _): &&(&str, Option<&str>, &str)| {
            line.contains(words) && (from.is_none() || *from == ask.from.as_deref())
        };
        let known = self.answers.iter().find(fits);
        known.map(|(_, _, answer)| (*answer).to_owned())
    }
}

impl System for Written {
    fn args(&self, pid: u32) -> Option<String> {
        let its = self.args.iter().find(|(at, _)| *at == pid);
        its.map(|(_, args)| (*args).to_owned())
    }
    fn open_files(&self, pid: u32) -> Vec<Open> {
        let its = self.open.iter().filter(|(at, _)| *at == pid);
        its.map(|(_, open)| open.clone()).collect()
    }
    fn device(&self, terminal: &str) -> Option<u64> {
        let known = self.devices.iter().find(|(name, _)| *name == terminal);
        known.map(|(_, number)| *number)
    }
    fn typed_at(&self, _: &str) -> Option<u128> {
        Some(self.now())
    }
    fn now(&self) -> u128 {
        1_000_000_000_000
    }
    fn program(&self, pid: u32) -> Option<PathBuf> {
        let (_, args) = self.args.iter().find(|(at, _)| *at == pid)?;
        let name = args.split_whitespace().next()?.to_ascii_lowercase();
        Some(Path::new("/usr/local/bin").join(name))
    }
    fn installed(&self, name: &str) -> Option<PathBuf> {
        Some(Path::new("/usr/local/bin").join(name))
    }
    fn read(&self, _: &Path) -> Option<String> {
        None
    }
    fn names(&self, _: &Path) -> Vec<String> {
        self.names.iter().map(|name| (*name).to_owned()).collect()
    }
    fn variable(&self, _: u32, _: &str) -> Option<String> {
        None
    }
    fn ask(&self, ask: &Ask) -> Option<String> {
        self.asked.lock().unwrap().push(ask.clone());
        self.answer(ask)
    }
    fn said(&self, ask: &Ask, within: Duration) -> Option<String> {
        let before = self.asked.lock().unwrap().contains(ask);
        (before && self.since < within).then(|| self.answer(ask))?
    }
}

/// `pid ppid stat tty comm`, a line each.
pub(super) fn processes(listing: &str) -> Vec<Process> {
    let one = |line: &str| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let [pid, parent, state, terminal, program @ ..] = words.as_slice() else {
            return None;
        };
        Some(Process {
            pid: pid.parse().ok()?,
            parent: parent.parse().ok()?,
            state: (*state).to_owned(),
            terminal: (*terminal != "??").then(|| (*terminal).to_owned()),
            program: program.join(" "),
        })
    };
    listing.lines().filter_map(one).collect()
}

fn look(listing: &str, system: &Written) -> Look {
    Look::of(processes(listing), Box::new(system.clone()))
}

fn agent_named(look: &Look, named: Option<&str>) -> Option<u32> {
    let find = |place: &Place| look.program_in(place, |pid| look.is_program(pid, &["agent"]));
    let is_named = |pid: &u32| named.is_some() && look.args(*pid).as_deref() == named;
    look.find(20, &Seen::default(), find, is_named)
        .map(|(pid, _)| pid)
}

/// The program `agent` in what the tab with the shell 20 shows.
fn agent(look: &Look) -> Option<u32> {
    agent_named(look, None)
}

fn kept(look: &Look) -> Option<Kept> {
    look.kept_in(20, &Seen::default())
}

const TAB: &str = "20 1 Ss ttys001 -zsh\n";

#[test]
fn a_tmux_client_shows_the_pane_its_terminal_is_on() {
    // A second client of a group ("one-1"), and a program that manages sessions with clients of
    // its own: one draws on no terminal, one on a terminal inside.
    let system = Written {
        args: vec![
            (21, "tmux new-session -t one"),
            (23, "tmux -C attach -t two"),
            (24, "tmux attach -t two"),
        ],
        answers: vec![(
            "list-clients",
            None,
            "c\t/dev/ttys001\t31\t30\t$1\tone-1\tFix it\nc\t\t32\t30\t$2\ttwo\tother\nc\t/dev/ttys009\t32\t30\t$2\ttwo\tother\n\
             p\t31\np\t32\n",
        )],
        ..Written::default()
    };
    let listing = TAB.to_owned()
        + "21 20 S+ ttys001 tmux\n22 20 S+ ttys001 manager\n23 22 S+ ttys001 tmux\n24 22 S+ ttys009 tmux\n\
           30 1 Ss ?? tmux\n31 30 Ss ttys002 zsh\n33 31 S+ ttys002 agent\n32 30 Ss ttys003 zsh\n34 32 S+ ttys003 agent\n";
    let look = look(&listing, &system);
    assert_eq!(agent(&look), Some(33));
    assert_eq!(kept(&look).unwrap().back, "tmux attach -d -t=one-1");
    assert_eq!(
        system.asked.lock().unwrap().len(),
        1,
        "one question for all of them"
    );
    assert!(look.is_kept(34) && !look.is_kept(22));
}

/// What a pane shows is asked in every look. Which sessions there are hardly changes, and every
/// server on the computer is asked for them: once for the looks of a while.
#[test]
fn the_sessions_there_are_are_asked_for_now_and_then() {
    let bound = "/private/tmp/tmux-501/default".to_owned();
    let system = Written {
        args: vec![(21, "tmux attach -t FERN"), (30, "tmux")],
        open: vec![(
            30,
            Open::Socket {
                own: 9,
                peer: 0,
                bound,
                there: String::new(),
            },
        )],
        answers: vec![
            (
                "list-clients",
                None,
                "c\t/dev/ttys001\t31\t30\t$0\tFERN\t\np\t31\n",
            ),
            ("list-sessions", None, "$0\tFERN\n$1\tPINE\n"),
        ],
        ..Written::default()
    };
    let listing = TAB.to_owned() + "21 20 S+ ttys001 tmux\n30 1 Ss ?? tmux\n31 30 Ss ttys002 zsh\n";
    // How often each question was asked, after one more look.
    let asked = |system: &Written| {
        let look = look(&listing, system);
        let all: Vec<String> = look.sessions().into_iter().map(|kept| kept.name).collect();
        assert_eq!(all, ["FERN", "PINE"]);
        assert_eq!(kept(&look).unwrap().name, "FERN");
        let asked = system.asked.lock().unwrap();
        ["list-clients", "list-sessions"].map(|question| {
            let is_it = |ask: &&Ask| ask.args.iter().any(|word| word == question);
            asked.iter().filter(is_it).count()
        })
    };
    assert_eq!(asked(&system), [1, 1]);
    assert_eq!(asked(&system), [2, 1]);
    let later = Written {
        since: SESSIONS_STAND_FOR,
        ..system.clone()
    };
    assert_eq!(asked(&later), [3, 2]);
}

/// An answer is there for the looks that come after it, for as long as they say.
#[test]
fn what_a_tool_answered_before() {
    let ask = |word: &str| Ask {
        whom: "the test of what a tool answered before".to_owned(),
        program: PathBuf::from("/bin/echo"),
        args: vec![word.to_owned()],
        env: Vec::new(),
        from: None,
    };
    let (fern, pine) = (ask("FERN"), ask("PINE"));
    let minute = Duration::from_secs(60);
    assert_eq!(Here.said(&fern, minute), None);
    assert_eq!(Here.ask(&fern).as_deref(), Some("FERN\n"));
    assert_eq!(Here.said(&fern, minute).as_deref(), Some("FERN\n"));
    assert_eq!(Here.said(&fern, Duration::ZERO), None);
    assert_eq!(Here.said(&pine, minute), None);
}

#[test]
fn a_popup_of_tmux_is_what_is_shown_only_when_the_screen_says_so() {
    let system = Written {
        args: vec![(21, "tmux"), (33, "UNDER"), (36, "POPUP")],
        answers: vec![(
            "list-clients",
            None,
            "c\t/dev/ttys001\t31\t30\t$0\t0\t\np\t31\n",
        )],
        ..Written::default()
    };
    let listing = TAB.to_owned()
        + "21 20 S+ ttys001 tmux\n30 1 Ss ?? tmux\n31 30 Ss ttys002 zsh\n33 31 S+ ttys002 agent\n\
           35 30 Ss ttys004 sh\n36 35 S+ ttys004 agent\n";
    let look = look(&listing, &system);
    assert_eq!(agent_named(&look, Some("POPUP")), Some(36));
    assert_eq!(agent_named(&look, Some("UNDER")), Some(33));
    // Somebody else's popup, for all that is known.
    assert_eq!(agent(&look), Some(33));
}

/// screen as macOS ships it: the server is the client's child until it was left once.
fn screen(
    windows: &str,
    answers: Vec<(&'static str, Option<&'static str>, &'static str)>,
) -> (Look, Written) {
    let bound = "/run/screen/S-me/22.old".to_owned();
    let system = Written {
        args: vec![
            (21, "screen -S old"),
            (22, "SCREEN -S old"),
            (33, "one"),
            (34, "two"),
            (41, "tmux"),
        ],
        open: vec![
            (22, Open::Device(301)),
            (
                22,
                Open::Socket {
                    own: 9,
                    peer: 0,
                    bound,
                    there: String::new(),
                },
            ),
        ],
        devices: vec![("ttys001", 301)],
        // It was renamed since.
        names: vec!["7.other", "22.api"],
        answers,
        ..Written::default()
    };
    let listing = format!("{TAB}21 20 S+ ttys001 screen\n22 21 Ss ?? SCREEN\n{windows}");
    (look(&listing, &system), system)
}

const ONE: &str = "31 22 Ss ttys002 login\n33 31 S+ ttys002 agent\n";
const TWO: &str = "31 22 Ss ttys002 login\n33 31 S+ ttys002 agent\n32 22 Ss ttys003 login\n34 32 S+ ttys003 agent\n";

#[test]
fn a_window_of_screen_that_is_not_in_view_is_not_shown() {
    // Only one window: nothing is asked.
    let (look, system) = screen(ONE, Vec::new());
    assert_eq!(agent(&look), Some(33));
    assert!(system.asked.lock().unwrap().is_empty());
    let kept = kept(&look).unwrap();
    assert_eq!(
        (kept.name.as_str(), kept.back.as_str()),
        ("api", "screen -d -r 22.api")
    );
}

/// The numbers are asked from each window's own terminal: the ones its programs were told when
/// they started are wrong once two windows have changed places.
#[test]
fn the_window_in_view_is_told_by_its_number() {
    let answers = vec![
        ("%n %+p", Some("ttys001"), "1 21"),
        ("%n", Some("ttys002"), "1"),
        ("%n", Some("ttys003"), "0"),
    ];
    let (look, system) = screen(TWO, answers);
    assert_eq!(agent(&look), Some(33));
    let asked = system.asked.lock().unwrap();
    assert!(
        asked
            .iter()
            .all(|ask| ask.args[1] == "22.api" && ask.env[0].1 == "/run/screen/S-me")
    );
    drop(asked);
    // The answer is for another client of the session.
    let (look, _) = screen(TWO, vec![("%n %+p", None, "1 99"), ("%n", None, "1")]);
    assert_eq!(agent(&look), None);
    // The screen itself says which one it is: nothing is asked.
    let (look, system) = screen(TWO, Vec::new());
    assert_eq!(agent_named(&look, Some("two")), Some(34));
    assert!(system.asked.lock().unwrap().is_empty());
}

#[test]
fn a_keeper_inside_a_keeper() {
    // tmux in the second of two windows of screen.
    let answers = vec![
        ("%n %+p", None, "1 21"),
        ("%n", Some("ttys003"), "1"),
        ("%n", Some("ttys002"), "0"),
        (
            "list-clients",
            None,
            "c\t/dev/ttys003\t51\t50\t$0\tinner\t\np\t51\n",
        ),
    ];
    let windows = "31 22 Ss ttys002 login\n33 31 S+ ttys002 agent\n32 22 Ss ttys003 login\n41 32 S+ ttys003 tmux\n\
                   50 1 Ss ?? tmux\n51 50 Ss ttys008 zsh\n52 51 S+ ttys008 agent\n";
    let (look, _) = screen(windows, answers);
    let find = |place: &Place| look.program_in(place, |pid| look.is_program(pid, &["agent"]));
    let (pid, way) = look.find(20, &Seen::default(), find, |_| false).unwrap();
    assert_eq!(pid, 52);
    let by: Vec<&str> = way.iter().map(|step| step.view.kept.by).collect();
    assert_eq!(by, ["screen", "tmux"]);
    assert_eq!(kept(&look).unwrap().by, "screen", "the pane's own");
}

#[test]
fn a_session_with_one_program_is_found_by_its_socket() {
    let socket = |own, peer, bound: &str, there: &str| {
        let (bound, there) = (bound.to_owned(), there.to_owned());
        Open::Socket {
            own,
            peer,
            bound,
            there,
        }
    };
    let system = Written {
        args: vec![(21, "dtach -c /tmp/api agent")],
        open: vec![
            (21, socket(5, 7, "", "/tmp/api")),
            (40, socket(6, 0, "/tmp/other", "")),
            (41, socket(4, 0, "/tmp/api", "")),
        ],
        ..Written::default()
    };
    let listing = TAB.to_owned()
        + "21 20 S+ ttys001 dtach\n40 1 Ss ?? dtach\n41 1 Ss ?? dtach\n42 41 Ss+ ttys005 agent\n43 40 Ss+ ttys006 agent\n";
    let look = look(&listing, &system);
    assert_eq!(agent(&look), Some(42));
    assert_eq!(kept(&look).unwrap().back, "dtach -a /tmp/api");
    let all: Vec<String> = look.sessions().into_iter().map(|kept| kept.name).collect();
    assert_eq!(all, ["other", "api"]);
}

#[test]
fn another_terminal_inside_the_pane() {
    let system = Written {
        args: vec![(23, "tmux attach"), (25, "ONE"), (26, "TWO")],
        answers: vec![(
            "list-clients",
            None,
            "c\t/dev/ttys040\t31\t30\t$0\tw\t\np\t31\n",
        )],
        ..Written::default()
    };
    // `script -q FILE tmux attach`: one inside, so it is that one.
    let recorded = TAB.to_owned()
        + "22 20 S+ ttys001 script\n23 22 Ss+ ttys040 tmux\n30 1 Ss ?? tmux\n31 30 Ss ttys002 zsh\n33 31 S+ ttys002 agent\n";
    let recorded = look(&recorded, &system);
    assert_eq!(agent(&recorded), Some(33));
    assert_eq!(kept(&recorded).unwrap().name, "w");
    // A program that shows one of several agents, each on a terminal of its own.
    let several = TAB.to_owned()
        + "22 20 S+ ttys001 manager\n25 22 Ss+ ttys041 agent\n26 22 Ss+ ttys042 agent\n";
    let several = look(&several, &system);
    assert_eq!(agent(&several), None);
    assert_eq!(agent_named(&several, Some("TWO")), Some(26));
}

fn record(pid: u32, name: &str, job: Option<&str>, parked: Option<&str>) -> Record {
    let mut value = serde_json::json!({ "pid": pid, "sessionId": format!("s{pid}"), "name": name, "kind": "interactive" });
    if let Some(job) = job {
        value["kind"] = "bg".into();
        value["jobId"] = job.into();
    }
    if let Some(parked) = parked {
        value["parkedJobId"] = parked.into();
    }
    sessions::record(&value).unwrap()
}

/// Claude Code 2.1.355, as recorded: two tabs whose conversations went to the background.
#[test]
fn a_tab_shows_the_job_its_claude_is_attached_to() {
    let system = Written {
        args: vec![
            (21, "claude --name DESIGN"),
            (24, "claude"),
            (50, "claude daemon run --origin transient"),
        ],
        ..Written::default()
    };
    // The supervisor runs below the first tab's claude, and with it everybody's jobs.
    let listing = TAB.to_owned()
        + "21 20 S+ ttys001 claude\n50 21 Ss ?? claude\n51 50 S ?? claude bg-pty-host\n52 51 Ss+ ttys007 claude\n\
           53 50 S ?? claude bg-pty-host\n54 53 Ss+ ttys008 claude\n23 1 Ss ttys002 -zsh\n24 23 S+ ttys002 claude\n";
    let shows = |tab: u32, title: &str, attached: &[u32]| {
        let mut look = look(&listing, &system);
        look.records = vec![
            record(21, "DESIGN", None, Some("4371551c")),
            record(24, "w-67", None, Some("2f404386")),
            record(52, "DESIGN", Some("4371551c"), None),
            record(54, "count to three", Some("2f404386"), None),
        ];
        look.attached = attached.iter().copied().collect();
        let seen = Seen::on(title, &[]);
        sessions::resolve(&look, Some(tab), &seen).map(|record| record.pid)
    };
    assert_eq!(shows(20, "✳ DESIGN", &[21, 24]), Some(52));
    assert_eq!(shows(23, "count to three", &[21, 24]), Some(54));
    // At the list of agents: no conversation, and not the one that is over.
    assert_eq!(shows(20, "1 awaiting input · claude agents", &[24]), None);
    // A command that runs in the background has no record: nobody else's conversation is it.
    assert_eq!(shows(20, "sleep 100", &[21]), None);
}

/// It was opened with `claude --resume`, which turns into this by itself.
#[test]
fn a_claude_that_was_started_for_a_job_shows_that_one() {
    let long = "/Users/me/.local/share/claude/versions/2.1.355/claude.app/Contents/MacOS/claude attach f1b9ddbe";
    let system = Written {
        args: vec![(21, long)],
        ..Written::default()
    };
    let listing = TAB.to_owned()
        + "21 20 S+ ttys001 claude\n52 1 Ss+ ttys007 claude\n54 1 Ss+ ttys008 claude\n";
    let mut look = look(&listing, &system);
    look.records = vec![
        record(52, "same", Some("5653e9ec"), None),
        record(54, "same", Some("f1b9ddbe"), None),
    ];
    look.attached = HashSet::from([21]);
    let found = |title: &str| {
        sessions::resolve(&look, Some(20), &Seen::on(title, &[])).map(|record| record.pid)
    };
    assert_eq!(found(""), Some(54));
    assert_eq!(kept(&look).unwrap().back, "claude attach f1b9ddbe");
}

#[test]
fn what_is_typed_to_come_back() {
    let kept = |by, back: &str| Kept {
        by,
        name: "x".into(),
        back: back.into(),
        server: Some(1),
    };
    let tmux = kept("tmux", "tmux attach -d -t=x");
    assert_eq!(way_back("tmux", &tmux), "tmux attach -d -t=x");
    assert_eq!(
        way_back("/opt/homebrew/bin/tmux new -s x", &tmux),
        "tmux attach -d -t=x"
    );
    // What the person typed on purpose: taken over, looked at only, a command of their own.
    for own in [
        "tmux attach -d -t x",
        "tmux attach -r -t x",
        "wk x",
        "byobu",
    ] {
        assert_eq!(way_back(own, &tmux), own);
    }
    let screen = kept("screen", "screen -d -r 22.api");
    assert_eq!(
        way_back("screen -S api claude --continue", &screen),
        "screen -d -r 22.api"
    );
    assert_eq!(
        way_back("screen -d -R -S api claude", &screen),
        "screen -d -R -S api claude"
    );
    // The line that Varp itself typed up to 1.0.15, and nothing that a person would.
    assert_eq!(way_back("tmux attach -t=x", &tmux), "tmux attach -d -t=x");
    assert_eq!(way_back("tmux attach -t x", &tmux), "tmux attach -t x");
    assert_eq!(way_back("screen -x 22.api", &screen), "screen -d -r 22.api");
    assert_eq!(way_back("screen -x api", &screen), "screen -x api");
    let elsewhere = kept("screen", "SCREENDIR=/s screen -d -r 22.api");
    assert_eq!(
        way_back("SCREENDIR=/s screen -x 22.api", &elsewhere),
        "SCREENDIR=/s screen -d -r 22.api"
    );
    // Without a name it would take whichever was used last.
    assert_eq!(way_back("tmux attach -r", &tmux), "tmux attach -t=x -r");
    // Only the session is gone back into, not what stood next to it.
    for several in [
        "cd api && tmux",
        "tmux new -d -s x; tmux attach -t x",
        "git pull && command tmux new -s x",
    ] {
        let first = way_back(several, &tmux);
        assert_eq!(
            first == "tmux attach -d -t=x",
            !several.contains("command"),
            "{several}"
        );
    }
    assert_eq!(
        way_back("command tmux", &tmux),
        "command tmux attach -d -t=x"
    );
    assert_eq!(
        way_back("work x || tail -f tmux", &tmux),
        "work x || tail -f tmux"
    );
    assert!(leads_elsewhere("tmux") && leads_elsewhere("screen -S api"));
    assert!(!leads_elsewhere("tmux attach -t x") && !leads_elsewhere("wk x"));
    // A value that is hidden is not typed with its asterisks.
    assert_eq!(way_back("KEY=**** tmux", &tmux), "tmux attach -d -t=x");
    // A tmux that was started in a screen, for example: not this one's.
    assert_eq!(way_back("tmux", &screen), "tmux");
    // What stands in front of the program stays there.
    assert_eq!(
        way_back("LANG=C A_1=x/y tmux", &tmux),
        "LANG=C A_1=x/y tmux attach -d -t=x"
    );
    assert_eq!(way_back("a-b=c tmux", &tmux), "a-b=c tmux");
    assert!(
        is_keepers("TERM=xterm-256color tmux new") && !is_keepers("TERM=xterm-256color vim tmux")
    );
    assert!(is_keepers("screen -S x") && !is_keepers("wk x") && !is_keepers(""));
}

/// Neovim runs its server part without a terminal, and a terminal of its own below that.
#[test]
fn a_program_without_a_terminal_in_between() {
    let editor =
        TAB.to_owned() + "21 20 S+ ttys001 nvim\n22 21 Ss ?? nvim\n23 22 Ss+ ttys002 agent\n";
    let system = Written {
        args: vec![(23, "agent")],
        ..Written::default()
    };
    assert_eq!(agent(&look(&editor, &system)), Some(23));
    // A keeper's server is the child of the client that started it, with everybody's sessions.
    let server =
        TAB.to_owned() + "21 20 S+ ttys001 tmux\n22 21 Ss ?? tmux\n23 22 Ss+ ttys002 agent\n";
    assert_eq!(agent(&look(&server, &system)), None);
}

/// Each column in an `-o` of its own. The procps of Linux reads `-o pid=,ppid=` as one column,
/// the process id under the heading ",ppid=": nothing was found on Linux that way.
#[test]
fn ps_is_asked_for_each_column_by_itself() {
    let args = super::system::listing_args(&["pid=", "ppid=", "comm="]);
    assert_eq!(args, ["-ax", "-o", "pid=", "-o", "ppid=", "-o", "comm="]);
    let own = super::system::listed();
    assert_eq!(own.len(), 11);
    assert!(own.iter().all(|arg| !arg.contains(',')));
    let columns = own.iter().filter(|arg| arg.ends_with('='));
    assert_eq!(columns.count(), 5);
    // This computer's own `ps` takes them, and lists this very process below its parent.
    let all = super::system::Here::processes().expect("ps lists what runs");
    let me = std::process::id();
    assert!(
        all.iter()
            .any(|process| process.pid == me && process.parent > 0)
    );
}
