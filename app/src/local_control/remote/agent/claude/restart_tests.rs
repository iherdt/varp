use super::*;

const ID: &str = "01933c3f-fdc9-4152-b275-257d5cd2a1b9";
const OTHER: &str = "0cf8fd38-3e6b-49d2-a58f-d901af602c29";

fn on(model: &str, effort: &str) -> Settings {
    Settings {
        model: Some(model.to_owned()),
        effort: Some(effort.to_owned()),
    }
}

fn in_tmux(start: &str, args: &str) -> Stands {
    Stands {
        args: args.to_owned(),
        above: "zsh -ic work".to_owned(),
        tmux: Some((
            "/opt/homebrew/bin/tmux".into(),
            "/tmp/tmux-501/default".into(),
        )),
        start: start.to_owned(),
        ..Stands::default()
    }
}

#[test]
fn a_command_that_brought_the_conversation_back_does_it_again() {
    let way = |start: &str, args: &str| {
        way(
            &in_tmux(start, args),
            ID,
            "FERN",
            &on("claude-opus-5-6", "high"),
        )
    };
    let wrapper = r#""WK_SAFE='' zsh -ic 'wkb FERN; print; read -s -k 1 \"?[press any key]\"'""#;
    assert_eq!(
        way(
            wrapper,
            &format!("claude --name FERN --model=opus --resume {ID}")
        ),
        Ok(Way::Own)
    );
    assert_eq!(way(wrapper, &format!("claude --resume={ID}")), Ok(Way::Own));
    // It began the conversation, for the name it is given: it knows it by that.
    assert_eq!(
        way(wrapper, &format!("claude --session-id {ID}")),
        Ok(Way::Own)
    );
    // Began it, and nothing says that it would find it again.
    assert!(
        way(
            "zsh -ic 'agent; read'",
            &format!("claude --session-id {ID}")
        )
        .is_err()
    );
    assert!(way("./start.sh", "claude").is_err());
    // Another conversation since ("/clear"): the command would bring the old one.
    assert!(way(wrapper, &format!("claude --resume {OTHER}")).is_err());
}

/// tmux is told to start a shell (`default-command`), or the command of a pane ends in one: run
/// again it would be the shell alone, and the session would be gone.
#[test]
fn a_session_at_a_shell_never_gives_way_to_the_shell() {
    let resumed = format!("claude --resume {ID}");
    for start in [
        "reattach-to-user-namespace -l zsh",
        r#""exec \\$SHELL""#,
        "zsh",
        "byobu-shell",
        "",
    ] {
        for above in [
            "-zsh",
            "/bin/zsh --login",
            "bash --rcfile /tmp/rc -i",
            "zsh --no-rcs",
            "fish --no-config",
        ] {
            let stands = Stands {
                above: above.to_owned(),
                ..in_tmux(start, &resumed)
            };
            let way = way(&stands, ID, "x", &Settings::default());
            assert_eq!(way, Ok(Way::Typed(resumed.clone())), "{start} {above}");
        }
    }
    for running in [
        "zsh -ic work",
        "bash -c claude",
        "bash /tmp/start.sh",
        "bash --rcfile /tmp/rc start.sh",
        "node x",
        "fish --command=claude",
        "fish -f no-mark-prompt script.fish",
    ] {
        assert!(!is_shell_at_prompt(running), "{running}");
    }
    let varps = "fish -f no-mark-prompt --login --init-command set -g x (command -v y)";
    assert!(is_shell_at_prompt(varps));
}

fn window(starts_in: &str) -> Window {
    Window {
        program: "/usr/bin/screen".to_owned(),
        folder: "/var/folders/x/T/.screen".to_owned(),
        session: "22.api".to_owned(),
        number: "0".to_owned(),
        root: 31,
        starts_in: starts_in.to_owned(),
        zombie: String::new(),
        given: false,
    }
}

/// `screen -d -R -S api claude ...`: no shell is there to type at.
#[test]
fn claude_is_started_again_in_its_window_of_screen() {
    let stands = Stands {
        args: "claude --dangerously-skip-permissions --name api".to_owned(),
        above: "login -pflq me /usr/local/bin/claude --name api".to_owned(),
        window: Some(window("/Users/me")),
        ..Stands::default()
    };
    let now = on("claude-fable-5-2[1m]", "high");
    let Ok(Way::InWindow(command, _)) = way(&stands, ID, "api", &now) else {
        panic!("not in its window");
    };
    assert_eq!(
        command,
        format!(
            "claude --resume {ID} --dangerously-skip-permissions --model=claude-fable-5-2[1m] --effort=high"
        )
    );
    // What screen or a shell would read as more, or cut off, is not sent.
    let fits = |cwd: &str, starts: &str| message_for(&command, &window(starts), cwd).is_ok();
    assert!(fits("/Users/me/My Projects/über", "/Users/me"));
    for cwd in [
        "",
        "/tmp/a\"b",
        "/tmp/$HOME",
        "/tmp/a^b",
        "/tmp/`id`",
        &"/long".repeat(200),
    ] {
        assert!(!fits(cwd, "/Users/me"), "{cwd}");
        assert!(cwd.is_empty() || !fits("/Users/me", cwd), "{cwd}");
    }
}

#[test]
fn claude_itself_is_started_with_what_it_had() {
    let now = on("claude-fable-5-2[1m]", "max");
    let command = |args: &str| match way(&in_tmux("claude --chrome", args), ID, "x", &now) {
        Ok(Way::Command(command)) => Ok(command),
        Ok(other) => panic!("{other:?}"),
        Err(why) => Err(why),
    };
    assert_eq!(
        command("claude --chrome --model opus --resume old-one --permission-mode plan fix the bug"),
        Ok(format!(
            r"claude --resume {ID} --chrome --permission-mode plan --model=claude-fable-5-2\[1m\] --effort=max"
        ))
    );
    assert_eq!(
        command("node /opt/homebrew/bin/claude -c --dangerously-skip-permissions"),
        Ok(format!(
            r"claude --resume {ID} --dangerously-skip-permissions --model=claude-fable-5-2\[1m\] --effort=max"
        ))
    );
    // Words of its own that cannot be told from a message.
    let refused = command("claude --append-system-prompt be brief").unwrap_err();
    assert!(refused.contains("--append-system-prompt"), "{refused}");
    assert!(command("claude --settings {\"a\":\"$(id)\"}").is_err());
    // A message it was started with may hold words that read like options. They are never
    // taken for options: it would come back with permissions that it was not given.
    let refused =
        command("claude fix the crash when --dangerously-skip-permissions is set").unwrap_err();
    assert!(
        refused.contains("--dangerously-skip-permissions") && refused.contains("message"),
        "{refused}"
    );
    assert!(command("claude --chrome look at this --settings evil.json").is_err());
    assert!(command("claude review --permission-mode=bypassPermissions").is_err());
    // Other words with a dash in a message are words.
    assert_eq!(
        command("claude --chrome why does ls -la print --color codes"),
        Ok(format!(
            r"claude --resume {ID} --chrome --model=claude-fable-5-2\[1m\] --effort=max"
        ))
    );
    // What it is on is not known: nothing is said about it.
    let plain = way(&in_tmux("claude", "claude"), ID, "x", &Settings::default());
    assert_eq!(plain, Ok(Way::Command(format!("claude --resume {ID}"))));
}

/// Without it, it would look for the conversation in another folder: it ended, and was not back.
#[test]
fn a_variable_in_front_is_typed_again() {
    let typed = |typed: &str, hidden: bool| {
        let stands = Stands {
            args: "claude".to_owned(),
            above: "-zsh".to_owned(),
            typed: Some((typed.to_owned(), hidden)),
            ..Stands::default()
        };
        way(&stands, ID, "x", &Settings::default())
    };
    let plain = format!("claude --resume {ID}");
    let folder = "CLAUDE_CONFIG_DIR=/Users/me/.claude-work";
    let with = Ok(Way::Typed(format!("{folder} {plain}")));
    assert_eq!(typed(&format!("{folder} claude -c"), false), with);
    assert_eq!(typed("claude -c", false), Ok(Way::Typed(plain.clone())));
    // Somebody's own command, of which Claude Code is only a part.
    assert_eq!(typed("work x", false), Ok(Way::Typed(plain.clone())));
    assert!(typed("KEY=**** claude", true).is_err());
    let start = format!("{folder} claude");
    let in_pane = way(&in_tmux(&start, "claude"), ID, "x", &Settings::default());
    assert_eq!(in_pane, Ok(Way::Command(format!("{folder} {plain}"))));
}

#[test]
fn one_that_continues_or_begins_is_resumed() {
    let start = "claude --continue --name api || claude --name api";
    let found = way(
        &in_tmux(start, "claude --name api"),
        ID,
        "api",
        &Settings::default(),
    );
    assert_eq!(found, Ok(Way::Command(format!("claude --resume {ID}"))));
    assert!(!is_claude_itself("claude || work api") && !is_claude_itself("claude | tee x"));
}

/// To start it again means to close its window: nobody else's may be there.
#[test]
fn in_a_screen_with_more_windows_it_is_left_alone() {
    let stands = Stands {
        args: "claude".to_owned(),
        above: "login -pflq me claude".to_owned(),
        window: Some(window("/Users/me")),
        crowded: true,
        ..Stands::default()
    };
    let why = way(&stands, ID, "x", &Settings::default()).unwrap_err();
    assert!(why.contains("other windows"), "{why}");
}

#[test]
fn at_a_shell_it_is_typed() {
    let way = |above: &str| {
        let stands = Stands {
            args: "claude".to_owned(),
            above: above.to_owned(),
            ..Stands::default()
        };
        way(&stands, ID, "x", &Settings::default())
    };
    for shell in ["-zsh", "zsh -i", "/bin/bash --login", "-fish"] {
        assert_eq!(
            way(shell),
            Ok(Way::Typed(format!("claude --resume {ID}"))),
            "{shell}"
        );
    }
    for other in [
        "zsh -ic wkb FERN; print",
        "sh ./start.sh",
        "node server.js",
        "bash -lc x",
        "",
    ] {
        assert!(way(other).is_err(), "{other}");
    }
    // A pane of tmux with a shell in it, started without a command.
    let mut stands = in_tmux("", "claude --chrome");
    stands.above = "-zsh".to_owned();
    assert_eq!(
        super::way(&stands, ID, "x", &Settings::default()),
        Ok(Way::Typed(format!("claude --resume {ID} --chrome")))
    );
}

#[test]
fn what_the_scripts_say() {
    let printed = format!(
        "args=claude --resume {ID}\nparent=90203\nabove=zsh -ic wkb FERN\ntmux=/opt/homebrew/bin/tmux\nsocket=/private/tmp/tmux-501/default\nroot=90203\nstart=\"A='' zsh -ic 'wkb FERN'\"\npath=/opt/homebrew/bin:/Applications/Some App.app/bin\nstate=runs\n"
    );
    let stands = Stands::read(&printed).unwrap();
    assert_eq!(stands.root, 90203);
    assert_eq!(stands.start, "\"A='' zsh -ic 'wkb FERN'\"");
    assert!(stands.tmux.is_some() && stands.other.is_none());
    assert_eq!(
        stands.path,
        "/opt/homebrew/bin:/Applications/Some App.app/bin"
    );
    let odd = printed.replace("Some App", "$(id)`\"");
    assert_eq!(Stands::read(&odd).unwrap().path, "");
    // Cut off, or the session is gone: nothing is done.
    assert_eq!(Stands::read(printed.trim_end_matches("state=runs\n")), None);
    assert_eq!(Stands::read("state=gone\n"), None);
    // A socket that would not go into a script.
    let odd = printed.replace("/private/tmp/tmux-501/default", "/tmp/a\"; id; \"b");
    assert_eq!(Stands::read(&odd).unwrap().tmux, None);

    assert_eq!(
        went("back=123\n\"version\":\"2.1.354\"\n"),
        Went::Back("2.1.354".into())
    );
    assert_eq!(went("runs\n"), Went::Runs);
    assert_eq!(went("prompt\n"), Went::Prompt);
    assert!(matches!(went("silent\n"), Went::Lost(_)) && matches!(went(""), Went::Lost(_)));
}

#[test]
fn the_scripts_fit_between_single_quotes_and_are_shell() {
    let values = [
        ("@PID@", "12"),
        ("@PANE@", "%5"),
        ("@ID@", ID),
        ("@TMUX@", "/usr/bin/tmux"),
        ("@SOCKET@", "/tmp/tmux-501/default"),
        ("@ROOT@", "10"),
        ("@PARENT@", "11"),
        ("@HOLD@", "on"),
        (
            "@PATH@",
            "/opt/homebrew/bin:/Applications/Some App.app/bin:/usr/bin",
        ),
    ];
    let respawn = r#"mux respawn-pane -k -e "VARP_RESUME_FLAGS=--model=x --effort=high" -t "$t" || mux respawn-pane -k -t "$t""#;
    let in_screen = message_for(
        "claude --resume x",
        &window("/Users/me"),
        "/Users/me/My Work",
    )
    .unwrap();
    let in_screen: Vec<(&str, &str)> = in_screen
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .chain([("@PID@", "12"), ("@ID@", ID), ("@HOLD@", "on")])
        .collect();
    let scripts = [
        script(HOLD_WINDOW, &in_screen),
        script(&AGAIN.replace("@THEN@", IN_SCREEN), &in_screen),
        script(LOOK, &values),
        script(HOLD, &values),
        script(
            &AGAIN.replace("@THEN@", &IN_TMUX.replace("@RESPAWN@", respawn)),
            &values,
        ),
        script(&AGAIN.replace("@THEN@", TO_PROMPT), &values),
        script(&AGAIN.replace("@THEN@", FROM_PROMPT), &values),
    ];
    for script in scripts {
        // "$@" is the shell's own; what has to be filled in is in capitals.
        let left = script
            .split('@')
            .skip(1)
            .any(|part| part.starts_with(|c: char| c.is_ascii_uppercase()));
        assert!(!script.contains('\'') && !left, "{script}");
        let checked = Command::new("/bin/sh")
            .args(["-n", "-c", &script])
            .output()
            .unwrap();
        assert!(checked.status.success(), "{script}\n{checked:?}");
    }
}

#[test]
fn only_a_pane_of_tmux_goes_into_a_script() {
    let pane = |tmux: &str| {
        let value = json!({"pid": 1, "sessionId": ID, "tmux": tmux});
        pane_of(&super::super::super::super::sessions::record(&value).unwrap()).to_owned()
    };
    assert_eq!(pane("FERN:@125.%125"), "%125");
    assert_eq!(pane("a.b:@1.%7"), "%7");
    for none in ["", "FERN", "x:@1.%", "x:@1.%1;id", "x:@1.\"$(id)\""] {
        assert_eq!(pane(none), "", "{none}");
    }
}

/// How the test's own process stands: at no shell a person types into, and in no tmux pane named.
#[test]
fn the_look_at_a_process() {
    let machine = Machine::Here(Some(std::env::temp_dir()));
    let pid = std::process::id().to_string();
    let look = |pid: &str| {
        let values = [("@PID@", pid), ("@PANE@", ""), ("@ID@", ID)];
        machine
            .sh(&script(LOOK, &values), Duration::from_secs(20))
            .unwrap()
    };
    let stands = Stands::read(&look(&pid)).unwrap();
    assert!(!stands.args.is_empty() && stands.parent > 0 && stands.tmux.is_none());
    // No process has this number.
    assert_eq!(Stands::read(&look("99999999")), None);
}

/// A pane of a tmux server of its own, for the test by hand.
struct Tmux(String);

impl Tmux {
    fn run(&self, args: &[&str]) -> String {
        let out = Command::new("/opt/homebrew/bin/tmux")
            .env_remove("TMUX")
            .args(["-L", &self.0])
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Pane for Tmux {
    async fn look(&self) -> Result<(Vec<String>, usize), OpError> {
        let rows = self.run(&["capture-pane", "-p"]);
        let cols = self.run(&["display-message", "-p", "#{pane_width}"]);
        let rows = rows.lines().map(str::to_owned).collect();
        Ok((rows, cols.trim().parse().unwrap_or(80)))
    }

    async fn press(&self, keys: &[u8]) -> Result<(), OpError> {
        let keys: Vec<String> = keys.iter().map(|key| format!("{key:02x}")).collect();
        let mut args = vec!["send-keys", "-H"];
        args.extend(keys.iter().map(String::as_str));
        self.run(&args);
        Ok(())
    }
}

/// By hand, with a real session in a tmux server of its own:
/// `AGENT_TMUX=<socket name> AGENT_PID=<its process> [AGENT_STOP=1] [AGENT_SSH=me@localhost]
/// cargo test -p warp --lib --
/// --ignored --nocapture a_real_restart`.
#[tokio::test]
#[ignore = "needs a session in a tmux server of its own"]
async fn a_real_restart() {
    let pane = Tmux(std::env::var("AGENT_TMUX").unwrap());
    let pid: u32 = std::env::var("AGENT_PID").unwrap().parse().unwrap();
    let home = dirs::home_dir().unwrap();
    let look = super::super::super::super::keeper::Look::here().unwrap();
    let records = look.records;
    let record = records
        .into_iter()
        .find(|record| record.pid == pid)
        .unwrap();
    println!(
        "{} {} {:?} {:?}",
        record.session, record.version, record.tmux, record.update
    );
    let file = transcript::session_file(&home, &record.session);
    // `AGENT_SSH=<user>@localhost`: as if it ran on another computer.
    let place = match std::env::var("AGENT_SSH") {
        Ok(host) => Place::Far {
            route: far::Route(vec![host]),
            known: false,
        },
        Err(_) => Place::Here {
            home,
            file,
            seen: None,
        },
    };
    let found = Box::new(Found {
        record,
        place,
        last: None,
        numbers: Default::default(),
        read_at: None,
        named: true,
        confirmed: None,
        helpers: None,
    });
    let wish = Wish {
        stop_tasks: std::env::var("AGENT_STOP").is_ok(),
        one_of_all: false,
        typed: None,
    };
    let started = Instant::now();
    let done = restart(found, &pane, wish).await;
    let done = done.map_err(|err| (err.code, err.message));
    println!(
        "RESULT {done:?} after {:.1} s",
        started.elapsed().as_secs_f32()
    );
}

/// By hand: how each session that runs here would come back. Only looks: nothing is ended.
#[tokio::test]
#[ignore = "looks at the sessions that run on this computer"]
async fn how_the_sessions_here_would_come_back() {
    let look = super::super::super::super::keeper::Look::here().unwrap();
    let processes = &look.processes;
    let machine = match std::env::var("AGENT_SSH") {
        Ok(host) => Machine::Far(far::Route(vec![host])),
        Err(_) => Machine::Here(None),
    };
    for record in look.records.iter().cloned() {
        if !processes.contains_key(&record.pid) {
            continue;
        }
        let pid = record.pid.to_string();
        let values = [
            ("@PID@", &*pid),
            ("@PANE@", pane_of(&record)),
            ("@ID@", &*record.session),
        ];
        let printed = machine.run(script(LOOK, &values), LOOK_TIMEOUT).await;
        let stands = printed.as_deref().and_then(Stands::read);
        let way = stands
            .as_ref()
            .map(|stands| way(stands, &record.session, &record.name, &Settings::default()));
        println!(
            "WAY {} {} -> {:?} | second {:?} | {way:?} | path {}",
            record.name,
            record.version,
            record.update,
            stands.as_ref().and_then(|stands| stands.other),
            stands
                .as_ref()
                .map_or(0, |stands| stands.path.split(':').count()),
        );
    }
}
