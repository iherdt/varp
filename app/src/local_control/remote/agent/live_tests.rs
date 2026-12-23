use std::collections::HashMap;

use super::*;

fn home(name: &str) -> PathBuf {
    let home = std::env::temp_dir().join(format!("varp-live-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    welcome(&home);
    home
}

fn write(home: &Path, name: &str, report: &Value) -> PathBuf {
    let file = folder(home).join(name);
    std::fs::write(&file, report.to_string()).unwrap();
    file
}

fn small(pid: u32) -> Value {
    json!({ "v": 1, "pid": pid, "agent": { "id": "shop", "name": "Shop Agent" } })
}

fn table(rows: &[(u32, u32, &str)]) -> Processes {
    rows.iter()
        .map(|(pid, parent, command)| (*pid, (*parent, (*command).to_owned())))
        .collect::<HashMap<_, _>>()
}

#[test]
fn the_smallest_report() {
    let home = home("small");
    let file = write(&home, "a.json", &small(7));
    let report = Report::read(&file).unwrap();
    let said = serde_json::to_value(report.snapshot()).unwrap();
    assert_eq!(
        said,
        json!({
            "v": 1,
            "agent": { "id": "shop", "name": "Shop Agent" },
            "session": { "id": "pid-7", "far": false },
            "meters": [],
            "screen": { "ready": true },
            "can": ["message"],
            "choices": { "models": [], "efforts": [] },
        })
    );
    assert_eq!(report.chat(), None);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn what_is_not_right_is_left_out() {
    let home = home("wrong");
    for (name, text) in [
        ("a.json", "{".to_owned()),
        (
            "b.json",
            json!({ "v": 2, "pid": 7, "agent": { "id": "x" } }).to_string(),
        ),
        (
            "c.json",
            json!({ "v": 1, "agent": { "id": "x" } }).to_string(),
        ),
        (
            "d.json",
            json!({ "v": 1, "pid": 1, "agent": { "id": "x" } }).to_string(),
        ),
        (
            "e.json",
            json!({ "v": 1, "pid": 7, "agent": {} }).to_string(),
        ),
        ("f.json", " ".repeat(LARGEST as usize + 1)),
    ] {
        let file = folder(&home).join(name);
        std::fs::write(&file, text).unwrap();
        assert_eq!(Report::read(&file), None, "{name}");
    }
    let mut report = small(7);
    report["state"] = json!({ "is": "dancing" });
    report["model"] = json!("gpt");
    report["can"] = json!(["message", "fly", "interrupt", 3]);
    report["meters"] = json!([
        { "id": "context", "label": "Context", "used": 50, "size": 200 },
        { "id": "week", "percent": 140 },
        { "id": "five_hour", "percent": 20, "resets_at": 1000 },
        { "label": "no id", "percent": 3 },
        { "id": "no number" },
    ]);
    report["question"] =
        json!({ "id": "q", "text": "Go on?", "choices": [{ "id": 1, "text": "Yes" }] });
    let report = Report::read(&write(&home, "g.json", &report)).unwrap();
    let said = report.snapshot();
    assert_eq!((said.state, said.model), (None, None));
    // Nothing can be asked of it without a socket.
    assert_eq!(said.can, ["message"]);
    assert_eq!(said.screen.unwrap().question, None);
    let levels: Vec<_> = said.meters.iter().map(|m| (&*m.label, m.percent)).collect();
    assert_eq!(levels, [("Context", 25), ("week", 100)]);
    assert!(said.meters.iter().all(|meter| meter.at == report.at));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_report_belongs_to_the_pane_its_process_is_in() {
    let home = home("pane");
    let reports: Vec<Report> = [20, 31, 41, 52]
        .iter()
        .map(|pid| Report::read(&write(&home, &format!("{pid}.json"), &small(*pid))).unwrap())
        .collect();
    let look = Look::written(
        "10 1 Ss ttys001 /bin/zsh
        20 10 S+ ttys001 shop
        30 1 Ss ttys002 /bin/zsh
        35 30 S+ ttys002 /opt/claude
        31 35 S+ ttys002 shop
        40 1 Ss ttys003 /bin/zsh
        41 2 S+ ttys004 shop
        50 1 Ss ttys005 /bin/zsh
        51 50 S+ ttys005 shop
        52 51 S+ ttys005 shop",
        Vec::new(),
    );
    let seen = Seen::default();
    let found = |shell| in_pane(&look, Some(shell), &seen, &reports).map(|report| report.pid);
    assert_eq!(found(10), Some(20));
    assert_eq!(found(30), None, "an agent that Claude runs");
    assert_eq!(found(40), None);
    assert_eq!(found(50), Some(52));
    assert_eq!(in_pane(&look, None, &seen, &reports), None);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn what_an_ended_agent_left_is_removed() {
    let home = home("ended");
    let me = std::process::id();
    let mut gone = small(4_000_000);
    let other = home.join("kept.jsonl");
    gone["chat"] = json!("gone.jsonl");
    gone["socket"] = json!(other);
    let gone = write(&home, "gone.json", &gone);
    let chat = folder(&home).join("gone.jsonl");
    std::fs::write(&chat, "").unwrap();
    std::fs::write(&other, "").unwrap();
    write(&home, "me.json", &small(me));
    write(&home, ".half.json", &small(me));
    let processes = table(&[(me, 1, "test")]);
    let pids = |found: Vec<Report>| found.iter().map(|r| r.pid).collect::<Vec<_>>();
    // The list of processes may be older than the report.
    assert_eq!(pids(reports(&home, &processes)), [me]);
    assert!(gone.exists());
    let hour_ago = SystemTime::now() - Duration::from_secs(3600);
    for file in [&gone, &folder(&home).join("me.json")] {
        let file = std::fs::File::options().write(true).open(file).unwrap();
        file.set_modified(hour_ago).ok();
    }
    reports(&home, &processes);
    assert!(!gone.exists() && !chat.exists());
    assert!(other.exists(), "not in the folder of the reports");
    // This process is younger than the report: the number was used before.
    assert!(!folder(&home).join("me.json").exists());
    std::fs::remove_dir_all(home).unwrap();
}

/// What a report names is beside it: a phone is not sent to a file or a socket elsewhere.
#[test]
fn what_a_report_names_stays_beside_it() {
    let home = home("beside");
    let reports = folder(&home);
    let outside = home.join("secret.jsonl");
    std::fs::write(&outside, "").unwrap();
    std::fs::write(reports.join("chat.jsonl"), "").unwrap();
    std::fs::create_dir_all(reports.join("shop")).unwrap();
    std::fs::write(reports.join("shop").join("chat.jsonl"), "").unwrap();
    std::os::unix::fs::symlink(&outside, reports.join("link.jsonl")).unwrap();
    let chat = |name: &str| {
        let mut said = small(7);
        said["chat"] = json!(name);
        let file = write(&home, "a.json", &said);
        Report::read(&file).unwrap().chat()
    };
    // What comes back is where the file really is: the folder for temporary files may itself
    // be reached through a link (`/var` on a Mac).
    let real = reports.canonicalize().unwrap();
    assert_eq!(chat("chat.jsonl"), Some(real.join("chat.jsonl")));
    assert_eq!(
        chat("shop/chat.jsonl"),
        Some(real.join("shop").join("chat.jsonl"))
    );
    // By its whole path too, as long as that is in the folder.
    let whole = reports.join("chat.jsonl");
    assert_eq!(chat(whole.to_str().unwrap()), Some(real.join("chat.jsonl")));
    // A link in the folder that leads to a file in the folder: the file it leads to.
    std::os::unix::fs::symlink(reports.join("chat.jsonl"), reports.join("same.jsonl")).unwrap();
    assert_eq!(chat("same.jsonl"), Some(real.join("chat.jsonl")));
    // Not a file elsewhere: by its path, through `..`, or through a link.
    assert_eq!(chat(outside.to_str().unwrap()), None);
    assert_eq!(chat("../../../secret.jsonl"), None);
    assert_eq!(chat("shop/../../../../secret.jsonl"), None);
    assert_eq!(chat("link.jsonl"), None);
    // Nor what is not there, or the folder itself.
    assert_eq!(chat("missing.jsonl"), None);
    assert_eq!(chat("."), None);
    assert_eq!(kept_in(&reports, &whole), Some(real.join("chat.jsonl")));
    assert_eq!(kept_in(&reports, &reports), None);
    assert_eq!(kept_in(&reports, &outside), None);
    assert_eq!(kept_in(&reports, &reports.join("link.jsonl")), None);

    // A report that is a link to a file elsewhere is no report.
    let elsewhere = home.join("elsewhere.json");
    std::fs::write(&elsewhere, small(7).to_string()).unwrap();
    let link = reports.join("b.json");
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    assert!(Report::read(&elsewhere).is_some());
    assert_eq!(Report::read(&link), None);
    std::fs::remove_dir_all(home).unwrap();
}

/// Whether an agent has ended, its process says. A report that cannot be read says nothing.
#[test]
fn a_report_that_cannot_be_read_does_not_say_that_its_agent_ended() {
    let home = home("unread");
    let me = std::process::id();
    let file = write(&home, "a.json", &small(me));
    let report = Report::read(&file).unwrap();
    assert!(!report.has_ended());
    // Half written, then gone: not known, and the process still runs.
    std::fs::write(&file, "{\"v\": 1, \"pid\"").unwrap();
    assert_eq!(report.again(), None);
    assert!(!report.has_ended());
    std::fs::remove_file(&file).unwrap();
    assert_eq!(report.again(), None);
    assert!(!report.has_ended());
    // A process that is not there has ended, whatever its report says.
    let file = write(&home, "b.json", &small(4_000_000));
    let gone = Report::read(&file).unwrap();
    assert!(gone.again().is_some());
    assert!(gone.has_ended());

    // The process a report is about was started before the report was written.
    assert!(is_its(Some(1_000), 5_000));
    assert!(is_its(Some(5_000 + SAME_START), 5_000));
    // The number went to a process that was started later.
    assert!(!is_its(Some(5_001 + SAME_START), 5_000));
    assert!(!is_its(None, 5_000));
    std::fs::remove_dir_all(home).unwrap();
}

/// Where the time a process began is worked out from the clock as it is now, a clock that is
/// set forward moves it past every report. A report that was taken for its process stays its
/// for as long as the same program has the number.
#[test]
fn a_clock_that_is_set_forward_does_not_end_an_agent_that_reports() {
    const HOUR: u64 = 3_600_000;
    // As ever while the times fit.
    assert!(is_its_still(Some(1_000), 5_000, None, Some("oak")));
    // The clock went an hour on: the same program has the number, as when it was taken.
    assert!(is_its_still(
        Some(1_000 + HOUR),
        5_000,
        Some("oak"),
        Some("oak")
    ));
    // Another program has it now, or the report was never taken for this process.
    assert!(!is_its_still(
        Some(1_000 + HOUR),
        5_000,
        Some("oak"),
        Some("sleep")
    ));
    assert!(!is_its_still(Some(1_000 + HOUR), 5_000, None, Some("oak")));
    assert!(!is_its_still(Some(1_000 + HOUR), 5_000, None, None));
    // No process has the number: it has ended.
    assert!(!is_its_still(None, 5_000, Some("oak"), None));
    assert!(!is_its_still(None, 5_000, Some("oak"), Some("oak")));
}

/// A conversation that an agent names is opened as the file it is, and never through a link
/// that was put in its place after it was checked.
#[test]
fn a_conversation_is_not_read_through_a_link_put_in_its_place() {
    use super::super::super::transcript::{self, Lines, Places};

    let home = home("swapped");
    let reports = folder(&home);
    let secret = home.join("secret.jsonl");
    std::fs::write(
        &secret,
        "{\"t\":\"text\",\"id\":\"1\",\"text\":\"not for a phone\"}\n",
    )
    .unwrap();
    let chat = reports.join("chat.jsonl");
    std::fs::write(&chat, "{\"t\":\"text\",\"id\":\"1\",\"text\":\"hello\"}\n").unwrap();
    let mut said = small(7);
    said["chat"] = json!("chat.jsonl");
    let named = Report::read(&write(&home, "a.json", &said))
        .unwrap()
        .chat()
        .unwrap();
    assert!(transcript::history(&named, Lines::Items, Places::Own).is_ok());
    assert!(transcript::lines_between(&named, Lines::Items, 0, 1_000).is_ok());
    // The file is taken away and a link to a file elsewhere stands where it was.
    std::fs::remove_file(&chat).unwrap();
    std::os::unix::fs::symlink(&secret, &chat).unwrap();
    assert!(transcript::history(&named, Lines::Items, Places::Own).is_err());
    assert!(transcript::lines_between(&named, Lines::Items, 0, 1_000).is_err());
    std::fs::remove_dir_all(home).unwrap();
}

/// An agent that takes requests: it answers each with the next of `answers`
/// and gives back what it was asked.
fn agent(socket: &Path, answers: Vec<Value>) -> tokio::task::JoinHandle<Vec<Value>> {
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move {
        let mut asked = Vec::new();
        for answer in answers {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            asked.push(serde_json::from_str(&line).unwrap());
            let answer = format!("{answer}\n");
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
        asked
    })
}

#[tokio::test]
async fn an_agent_with_a_socket_is_asked() {
    let home = home("ask");
    let mut said = small(7);
    said["session"] = json!({ "id": "s1", "name": "Fix\nthe login", "cwd": "/shop" });
    said["state"] = json!({ "is": "asking", "since": 5 });
    said["can"] = json!(["message", "say", "interrupt", "model", "effort"]);
    said["choices"] = json!({ "models": [{ "id": "m1", "name": "One" }], "efforts": [] });
    said["question"] = json!({
        "id": "q1", "title": "Shell", "details": ["ls", ""], "text": "Run it?",
        "choices": [{ "id": 1, "text": "Yes", "kind": "yes" }, { "id": 2, "text": "No", "kind": "no" }],
    });
    said["socket"] = json!("s.sock");
    let asked = agent(
        &folder(&home).join("s.sock"),
        vec![
            json!({}),
            json!({}),
            json!({ "error": { "code": "busy", "message": "not now" } }),
            json!({ "error": { "code": "strange" } }),
        ],
    );
    let file = write(&home, "a.json", &said);
    let report = Report::read(&file).unwrap();
    let snapshot = report.snapshot();
    assert_eq!(snapshot.session.name, "Fix the login");
    let screen = snapshot.screen.unwrap();
    assert!(!screen.ready);
    assert_eq!(screen.question.unwrap().choices.len(), 2);
    assert_eq!(report.listed().status, "waiting");

    let code = |done: Result<(), OpError>| done.unwrap_err().code;
    let answer = |question: &str, choice| Task::Answer {
        question: question.to_owned(),
        choice,
    };
    // None of these gets as far as the agent.
    assert_eq!(code(report.run(answer("q0", 1)).await), "stale");
    assert_eq!(code(report.run(answer("q1", 3)).await), "bad_request");
    assert_eq!(
        code(report.run(Task::Model("m2".into())).await),
        "bad_request"
    );
    assert_eq!(code(report.run(Task::Connectors).await), "bad_request");

    report.run(answer("q1", 2)).await.unwrap();
    report.run(Task::Say("Hello\nthere".into())).await.unwrap();
    assert_eq!(code(report.run(Task::Interrupt).await), "busy");
    assert_eq!(
        code(report.run(Task::Model("m1".into())).await),
        "unavailable"
    );
    assert_eq!(
        asked.await.unwrap(),
        [
            json!({ "do": "answer", "question": "q1", "choice": 2, "session": "s1" }),
            json!({ "do": "say", "text": "Hello\nthere", "session": "s1" }),
            json!({ "do": "interrupt", "session": "s1" }),
            json!({ "do": "model", "id": "m1", "session": "s1" }),
        ]
    );
    // It does not listen any more.
    assert_eq!(code(report.run(Task::Interrupt).await), "unavailable");
    // The question is answered: the report the client saw is old.
    said["question"] = Value::Null;
    write(&home, "a.json", &said);
    assert_eq!(code(report.run(answer("q1", 1)).await), "stale");
    std::fs::remove_file(&file).unwrap();
    assert_eq!(code(report.run(Task::Interrupt).await), "not_found");
    std::fs::remove_dir_all(home).unwrap();
}

/// `tools/report_agent.py` of the phone app, or another agent that reports
/// itself into the folder of this home: `VARP_REPORT_HOME=... cargo test -p
/// warp --lib a_running_reporter -- --ignored --nocapture`.
#[tokio::test]
#[ignore]
async fn a_running_reporter() {
    use super::super::super::transcript::{self, Lines, Places};

    let home = PathBuf::from(std::env::var("VARP_REPORT_HOME").unwrap());
    let look = Look::here().expect("a list of what runs");
    let mut running = reports(&home, &look.processes);
    let report = running.pop().expect("no agent reports itself");
    let shell = look.processes[&report.pid].0;
    let found = in_pane(&look, Some(shell), &Seen::default(), &[report]);
    let report = found.expect("not found from the shell");
    let last = || {
        let chat = report.again().unwrap().chat().unwrap();
        let mut said = transcript::history(&chat, Lines::Items, Places::Own).unwrap();
        said.items.pop().unwrap_or_default()
    };
    let now = || report.again().unwrap().snapshot();
    let asked = || now().screen.unwrap().question;
    let is = || report.again().unwrap().doing().unwrap();
    // A real agent takes its time.
    let until = async |what: &str, look: &dyn Fn() -> bool| {
        for _ in 0..100 {
            if look() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{what}");
    };
    println!("{:#}", serde_json::to_value(now()).unwrap());
    let before = last();
    report.run(Task::Say("Hello".into())).await.unwrap();
    until("no answer", &|| last()["t"] == "text" && last() != before).await;
    println!("{}", last());
    report.run(Task::Say("ask".into())).await.unwrap();
    until("no question", &|| asked().is_some()).await;
    let question = asked().unwrap();
    let answer = |choice| Task::Answer {
        question: question.id.clone(),
        choice,
    };
    report.run(answer(2)).await.unwrap();
    until("not done", &|| is() == Doing::Idle).await;
    println!("{}", last());
    println!(
        "again: {}",
        report.run(answer(2)).await.unwrap_err().message
    );
    let model = now().choices.models.pop().unwrap().id.to_string();
    report.run(Task::Model(model.clone())).await.unwrap();
    assert_eq!(now().model.unwrap().id, model);
    report.run(Task::Say("work".into())).await.unwrap();
    until("not working", &|| is() == Doing::Working).await;
    assert_eq!(report.again().unwrap().listed().status, "busy");
    report.run(Task::Interrupt).await.unwrap();
    until("not stopped", &|| is() == Doing::Idle).await;
    println!("{}", last());
    println!("{:#}", serde_json::to_value(now()).unwrap());
}
