use serde_json::{Value, json};

use super::state::{News, State as Said};
use super::*;
use tokio::sync::mpsc;

const ONE: &str = "01a28454-b71c-71a2-8da0-436c90c04acd";
const TWO: &str = "01a28454-c6bf-7703-a9cf-73e43241e6a2";
const BEGUN: u64 = 0x01a2_8454_b71c;

fn thread(id: &str, name: Option<&str>) -> Value {
    json!({
        "id": id, "name": name, "cwd": "/private/tmp/shop", "ephemeral": false,
        "parentThreadId": null, "model": "gpt-6.1-terra", "reasoningEffort": null,
        "status": {"type": "idle"},
    })
}

fn said(threads: &[Value]) -> Said {
    let mut said = Said::default();
    for value in threads {
        said.take("thread/started", None, &json!({ "thread": value }));
    }
    said
}

fn running(title: &str) -> Running {
    Running {
        pid: 7,
        cwd: "/tmp/shop".to_owned(),
        started: BEGUN - 500,
        title: title.to_owned(),
    }
}

fn found(said: &Said, running: &Running) -> Option<(String, By)> {
    shown(said.shown(), running).map(|(thread, by)| (thread.id.clone(), by))
}

#[test]
fn a_title_names_a_conversation() {
    assert!(says("Fix the login | shop", "Fix the login"));
    assert!(says("⠇ Fix the login | shop", "Fix the login"));
    assert!(says(
        "[ . ] Action Required | Fix the login | shop",
        "Fix the login"
    ));
    assert!(says(
        "A really long conversation name that goes on ... | work",
        "A really long conversation name that goes on and on"
    ));
    assert!(!says("Fix the login page | shop", "Fix the login"));
    assert!(!says("⠇ shop", "Fix the login"));
    assert!(!says("shop", ""));
}

#[test]
fn the_title_decides_between_conversations_of_one_folder() {
    let said = said(&[thread(ONE, Some("Fix it")), thread(TWO, Some("Build it"))]);
    let found = |title| found(&said, &running(title));
    assert_eq!(found("Build it | shop"), Some((TWO.to_owned(), By::Name)));
    assert_eq!(found("⠇ Fix it | shop"), Some((ONE.to_owned(), By::Name)));
    // A terminal that was just opened: both belong to others.
    assert_eq!(found("shop"), None);
}

#[test]
fn a_new_conversation_is_found_by_its_folder() {
    let one = [thread(ONE, None)];
    assert_eq!(
        found(&said(&one), &running("shop")),
        Some((ONE.to_owned(), By::Folder))
    );
    // It was there before this Codex was started.
    let later = Running {
        started: BEGUN + 60_000,
        ..running("shop")
    };
    assert_eq!(found(&said(&one), &later), None);
    let elsewhere = Running {
        cwd: "/tmp/other".to_owned(),
        ..running("shop")
    };
    assert_eq!(found(&said(&one), &elsewhere), None);
    // Two that could be it.
    let two = said(&[thread(ONE, None), thread(TWO, None)]);
    assert_eq!(found(&two, &running("shop")), None);
}

#[test]
fn helpers_and_unloaded_conversations_are_no_terminals() {
    let mut helper = thread(ONE, None);
    helper["ephemeral"] = json!(true);
    assert_eq!(found(&said(&[helper]), &running("shop")), None);
    let mut all = said(&[thread(ONE, Some("Fix it"))]);
    let gone = json!({ "threadId": ONE, "status": {"type": "notLoaded"} });
    all.take("thread/status/changed", None, &gone);
    assert_eq!(found(&all, &running("Fix it | shop")), None);
    let back = json!({ "threadId": ONE, "status": {"type": "idle"} });
    assert_eq!(all.take("thread/status/changed", None, &back), None);
    assert!(found(&all, &running("Fix it | shop")).is_some());
    // One nobody told about is asked for.
    let other = json!({ "threadId": TWO, "status": {"type": "idle"} });
    assert_eq!(
        all.take("thread/status/changed", None, &other).as_deref(),
        Some(TWO)
    );
}

#[test]
fn the_codex_of_a_pane() {
    let listing = "10 1 Ss ttys001 -zsh
        11 10 S+ ttys001 node
        12 11 S+ ttys001 /opt/lib/bin/codex
        13 12 S ?? /Users/me/.codex/packages/bin/codex
        40 1 Ss ttys002 -zsh
        41 40 S+ ttys002 claude
        42 41 S+ ttys002 codex";
    let find = |look: &Look, shell| process(look, shell, &Seen::on("own", &[]));
    // Not the server it started for everybody, and not one that Claude runs.
    let look = Look::written(listing, Vec::new());
    assert_eq!(find(&look, 10), Some((12, "own".to_owned())));
    assert_eq!(find(&look, 40), None);
}

fn asked(said: &mut Said, method: &str, params: Value) {
    let mut params = params;
    params["threadId"] = json!(ONE);
    assert_eq!(said.take(method, Some(&json!(0)), &params), None);
}

fn models() -> Value {
    json!({ "data": [
        {"id": "gpt-6.1-terra", "model": "gpt-6.1-terra", "displayName": "GPT-6.1 Terra", "hidden": false,
         "defaultReasoningEffort": "medium",
         "supportedReasoningEfforts": [{"reasoningEffort": "low"}, {"reasoningEffort": "xhigh"}]},
        {"id": "gpt-old", "model": "gpt-old", "displayName": "Old", "hidden": true,
         "defaultReasoningEffort": "low", "supportedReasoningEfforts": []},
    ]})
}

#[test]
fn a_snapshot_says_what_the_server_said() {
    let mut said = said(&[thread(ONE, Some("Fix it"))]);
    said.models(&models());
    let soon = super::super::now() / 1000 + 600;
    said.limits(&json!({
        "limitId": "codex",
        "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": soon},
        "secondary": {"usedPercent": 3, "windowDurationMins": 10080, "resetsAt": soon},
    }));
    // An update without the second window, and one of a single model.
    said.take(
        "account/rateLimits/updated",
        None,
        &json!({ "rateLimits": {"limitId": "codex", "primary": {"usedPercent": 13, "windowDurationMins": 300, "resetsAt": soon}, "secondary": null} }),
    );
    said.take(
        "account/rateLimits/updated",
        None,
        &json!({ "rateLimits": {"limitId": "codex_other", "primary": {"usedPercent": 99, "windowDurationMins": 300, "resetsAt": soon}} }),
    );
    let on = |method: &str, mut params: Value, said: &mut Said| {
        params["threadId"] = json!(ONE);
        assert_eq!(said.take(method, None, &params), None);
    };
    on(
        "thread/status/changed",
        json!({ "status": {"type": "active", "activeFlags": []} }),
        &mut said,
    );
    on("turn/started", json!({ "turn": {"id": "t1"} }), &mut said);
    on(
        "thread/tokenUsage/updated",
        json!({ "tokenUsage": {"last": {"totalTokens": 58_300}, "modelContextWindow": 475_000} }),
        &mut said,
    );
    let now = snapshot(&said, said.get(ONE).unwrap(), By::Name);
    assert_eq!(now.state.as_ref().unwrap().is, Doing::Working);
    assert_eq!(now.model.as_ref().unwrap().name, "GPT-6.1 Terra");
    assert_eq!(now.effort, None);
    assert_eq!(now.tokens, Some(58_300));
    let levels: Vec<(&str, u8)> = now.meters.iter().map(|m| (&*m.id, m.percent)).collect();
    assert_eq!(levels, [("context", 10), ("five_hour", 13), ("week", 3)]);
    let names: Vec<&str> = now.choices.efforts.iter().map(|c| &*c.name).collect();
    assert_eq!(names, ["Low", "Extra high"]);
    assert_eq!(now.choices.models.len(), 1);
    assert!(now.can.contains(&"say"));
    let screen = now.screen.unwrap();
    assert!(screen.ready);
    assert_eq!(screen.activity.as_deref(), Some("Working"));

    let command = json!({
        "type": "commandExecution", "id": "s1", "command": "/bin/zsh -lc 'cargo test'",
        "status": "inProgress", "commandActions": [{"type": "unknown", "command": "cargo test"}],
    });
    on("item/started", json!({ "item": command }), &mut said);
    let activity = said.get(ONE).unwrap().activity();
    assert_eq!(activity.as_deref(), Some("cargo test"));
    on(
        "turn/completed",
        json!({ "turn": {"id": "t1", "status": "completed"} }),
        &mut said,
    );
    on(
        "thread/status/changed",
        json!({ "status": {"type": "idle"} }),
        &mut said,
    );
    let now = snapshot(&said, said.get(ONE).unwrap(), By::Folder);
    assert_eq!(now.state.unwrap().is, Doing::Idle);
    assert_eq!(now.screen.unwrap().activity, None);
    assert!(!now.can.contains(&"say"));
}

#[test]
fn a_limit_that_started_over_is_left_out() {
    let mut said = said(&[thread(ONE, None)]);
    said.limits(&json!({
        "limitId": "codex",
        "primary": {"usedPercent": 90, "windowDurationMins": 300, "resetsAt": 1000},
        "secondary": {"usedPercent": 3, "windowDurationMins": 4320, "resetsAt": null},
    }));
    let meters = meters(&said, said.get(ONE).unwrap());
    assert_eq!(meters.len(), 1);
    assert_eq!(
        (&*meters[0].id, &*meters[0].label),
        ("limit:4320", "3 days")
    );
}

#[test]
fn a_command_to_approve() {
    let mut said = said(&[thread(ONE, Some("Fix it"))]);
    let amendment = json!({"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["/bin/zsh", "-lc", "touch ~/a"]}});
    asked(
        &mut said,
        "item/commandExecution/requestApproval",
        json!({
            "itemId": "x", "reason": "May I?", "command": "/bin/zsh -lc 'touch ~/a'",
            "availableDecisions": ["accept", amendment, {"new": {}}, "cancel"],
        }),
    );
    let now = snapshot(&said, said.get(ONE).unwrap(), By::Name);
    assert_eq!(now.state.unwrap().is, Doing::Asking);
    let screen = now.screen.unwrap();
    assert!(!screen.ready);
    let question = screen.question.unwrap();
    assert_eq!(question.title, "Run a command");
    assert_eq!(question.details, ["touch ~/a"]);
    assert_eq!(question.text, "May I?");
    let choices: Vec<(u32, &str)> = question.choices.iter().map(|c| (c.id, &*c.text)).collect();
    assert_eq!(
        choices,
        [
            (1, "Yes, proceed"),
            (
                2,
                "Yes, and don't ask again for commands that start with `touch ~/a`"
            ),
            (4, "No, and tell Codex what to do differently"),
        ]
    );
    let asked = said.question(ONE, &question.id).unwrap();
    assert_eq!(
        asked.reply(2),
        Some(ask::Reply::Send(json!({ "decision": amendment })))
    );
    assert_eq!(
        asked.reply(4),
        Some(ask::Reply::Send(json!({ "decision": "cancel" })))
    );
    assert_eq!(asked.reply(5), None);
    assert_eq!(asked.reply(0), None);
    // Answered in the terminal meanwhile.
    let resolved = json!({ "threadId": ONE, "requestId": 0 });
    said.take("serverRequest/resolved", None, &resolved);
    assert!(said.question(ONE, &question.id).is_none());
    assert_eq!(said.get(ONE).unwrap().doing(), Some(Doing::Idle));
}

#[test]
fn files_to_approve_are_named() {
    let mut said = said(&[thread(ONE, None)]);
    let change = json!({
        "type": "fileChange", "id": "f1", "status": "inProgress",
        "changes": [{"path": "/x/a.txt"}, {"path": "/x/b.txt"}],
    });
    said.take(
        "item/started",
        None,
        &json!({ "threadId": ONE, "item": change }),
    );
    asked(
        &mut said,
        "item/fileChange/requestApproval",
        json!({ "itemId": "f1", "reason": null }),
    );
    let thread = said.get(ONE).unwrap();
    let question = ask::question(thread, &thread.asked[0]).unwrap();
    assert_eq!(question.details, ["/x/a.txt", "/x/b.txt"]);
    assert_eq!(question.choices.len(), 3);
}

#[test]
fn several_questions_are_asked_one_after_the_other() {
    let mut said = said(&[thread(ONE, None)]);
    let option = |label| json!({ "label": label, "description": "" });
    asked(
        &mut said,
        "item/tool/requestUserInput",
        json!({ "questions": [
            {"id": "colour", "header": "Colour", "question": "Which colour?", "options": [option("Red"), option("Blue")]},
            {"id": "size", "header": "Size", "question": "Which size?", "options": [option("Small"), option("Large")]},
        ]}),
    );
    let first = said.get(ONE).unwrap().asked[0].clone();
    let question = ask::question(said.get(ONE).unwrap(), &first).unwrap();
    assert_eq!(question.text, "Which colour?");
    let Some(ask::Reply::More(left)) = first.reply(2) else {
        panic!("a second question is left");
    };
    let next = ask::question(said.get(ONE).unwrap(), &left).unwrap();
    assert_eq!(next.text, "Which size?");
    assert_ne!(next.id, question.id);
    assert_eq!(
        left.reply(1),
        Some(ask::Reply::Send(json!({ "answers": {
            "colour": {"answers": ["Blue"]}, "size": {"answers": ["Small"]},
        }})))
    );
}

#[test]
fn what_only_the_terminal_can_answer_is_no_question() {
    let mut said = said(&[thread(ONE, None)]);
    asked(
        &mut said,
        "mcpServer/elicitation/request",
        json!({ "mode": "url", "message": "Sign in", "url": "https://example.com" }),
    );
    let now = snapshot(&said, said.get(ONE).unwrap(), By::Name);
    assert_eq!(now.state.unwrap().is, Doing::Asking);
    assert_eq!(now.screen.unwrap().question, None);
}

#[test]
fn a_command_without_its_shell() {
    assert_eq!(ask::unwrapped("/bin/zsh -lc 'ls -la'"), "ls -la");
    assert_eq!(
        ask::unwrapped(r#"/bin/bash -c "echo \"hi\" \$HOME""#),
        r#"echo "hi" $HOME"#
    );
    assert_eq!(ask::unwrapped(r"/bin/zsh -lc 'echo it'\''s'"), "echo it's");
    assert_eq!(ask::unwrapped("git log -c x"), "git log -c x");
}

#[test]
fn the_words_for_a_lead_are_marked_in_a_codex_conversation() {
    use super::super::{LEAD, UNLEAD};
    let said = |id: &str, text: &str| {
        let item =
            json!({ "type": "userMessage", "id": id, "content": [{"type": "text", "text": text}] });
        json!({ "turnId": "t", "item": item })
    };
    let found = items::history(&[said("u1", LEAD), said("u2", "status?"), said("u3", UNLEAD)]);
    let leads: Vec<Option<bool>> = found.iter().map(|item| item["lead"].as_bool()).collect();
    assert_eq!(leads, [Some(true), None, Some(false)]);
    assert_eq!(found[0]["text"], LEAD);
    assert!(found[1].get("lead").is_none());
}

#[test]
fn history_in_the_items_every_client_knows() {
    let entry = |item: Value| json!({ "turnId": "t", "item": item, "startedAtMs": 1_797_516_500_473_u64, "completedAtMs": 1_797_516_500_473_u64 });
    let found = items::history(&[
        entry(
            json!({ "type": "userMessage", "id": "u", "content": [{"type": "text", "text": "Hello"}, {"type": "localImage", "path": "/a.png"}] }),
        ),
        entry(json!({ "type": "reasoning", "id": "r", "summary": ["hm"] })),
        entry(
            json!({ "type": "fileChange", "id": "f", "status": "declined", "changes": [{"path": "/x/a.txt"}] }),
        ),
        entry(json!({ "type": "agentMessage", "id": "a", "text": "Done." })),
        entry(
            json!({ "type": "mcpToolCall", "id": "m", "status": "inProgress", "server": "gmail", "tool": "list_mail" }),
        ),
    ]);
    let at = "2026-12-17T14:08:20.473Z";
    assert_eq!(
        found,
        [
            json!({ "t": "user", "id": "u", "text": "Hello", "images": 1, "at": at }),
            json!({ "t": "tool", "id": "f", "name": "fileChange", "label": "Edit a.txt", "files": ["/x/a.txt"], "at": at }),
            json!({ "t": "done", "id": "f", "error": true }),
            json!({ "t": "text", "id": "a", "text": "Done.", "at": at }),
            json!({ "t": "tool", "id": "m", "name": "mcpToolCall", "label": "gmail: list mail", "at": at }),
        ]
    );
}

#[test]
fn a_followed_conversation_is_told_what_is_new() {
    let mut said = said(&[thread(ONE, None)]);
    let mut news = said.get_mut(ONE).unwrap().listen();
    let step =
        |status: &str| json!({ "type": "webSearch", "id": "w", "query": "rust", "status": status });
    let on = |method: &str, item: Value, said: &mut Said| {
        said.take(method, None, &json!({ "threadId": ONE, "item": item }));
    };
    on("item/started", step("inProgress"), &mut said);
    on("item/completed", step("completed"), &mut said);
    // One whose beginning was not told.
    on(
        "item/completed",
        json!({ "type": "webSearch", "id": "v", "query": "go" }),
        &mut said,
    );
    said.take("thread/reverted", None, &json!({ "threadId": ONE }));
    let kinds = |news: News| match news {
        News::Items(items) => items
            .iter()
            .map(|item| item["t"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>(),
        News::Reverted => vec!["reverted".to_owned()],
    };
    assert_eq!(kinds(news.try_recv().unwrap()), ["tool"]);
    assert_eq!(kinds(news.try_recv().unwrap()), ["done"]);
    assert_eq!(kinds(news.try_recv().unwrap()), ["tool", "done"]);
    assert_eq!(kinds(news.try_recv().unwrap()), ["reverted"]);
    said.close();
    assert!(news.try_recv().is_err());
}

/// Against a real Codex: `VARP_LIVE_CODEX` is the socket (`tmux -L`) and the
/// session of a throwaway one at its prompt. It sends messages, which count
/// against the account's limits.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a running Codex"]
async fn live() {
    let there = std::env::var("VARP_LIVE_CODEX").unwrap();
    let (socket, session) = there.split_once(' ').unwrap();
    let pane = || {
        let out = std::process::Command::new("/opt/homebrew/bin/tmux")
            .env_remove("TMUX")
            .args(["-L", socket, "display", "-p", "-t", session])
            .arg("#{pane_pid}\t#{pane_title}")
            .output()
            .unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        let (pid, title) = out.trim().split_once('\t').unwrap();
        (pid.parse::<u32>().unwrap(), title.to_owned())
    };
    let keys = |keys: &[&str]| {
        std::process::Command::new("/opt/homebrew/bin/tmux")
            .env_remove("TMUX")
            .args(["-L", socket, "send-keys", "-t", session])
            .args(keys)
            .status()
            .unwrap();
    };
    server::live_on(tokio::runtime::Handle::current());
    let look = || async {
        let (pid, title) = pane();
        let look = Look::here().expect("a list of what runs");
        let running = super::running(&look, Some(pid), &Seen::on(&title, &[]));
        find(running.expect("a Codex in the pane")).await
    };
    async fn until(found: &mut Found, what: &str, is: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let start = Instant::now();
        loop {
            let now = found.snapshot().await;
            if let Some(now) = now.filter(|now| is(now)) {
                println!("{:>6} ms {what}", start.elapsed().as_millis());
                return now;
            }
            assert!(start.elapsed().as_secs() < 90, "{what}: not seen");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let idle = |now: &Snapshot| now.state.as_ref().is_some_and(|s| s.is == Doing::Idle);

    let mut found = look().await.expect("the server");
    assert!(
        matches!(found.thread, Some((_, By::Folder))),
        "{:?}",
        found.running
    );
    let thread = found.thread.clone().unwrap().0;
    let (tx, mut rx) = mpsc::channel(64);
    let (answer, follow, _) = open_chat(thread.clone(), "chat".to_owned(), tx)
        .await
        .unwrap();
    println!("opened before the first message: {answer}");
    keys(&["-l", "Reply with exactly: one"]);
    tokio::time::sleep(Duration::from_millis(300)).await;
    keys(&["Enter"]);
    until(&mut found, "the first answer", |now| {
        idle(now) && now.tokens.is_some()
    })
    .await;
    // It gets its name.
    let start = Instant::now();
    loop {
        found = carried_on(found, look().await.unwrap());
        if matches!(found.thread, Some((_, By::Name))) {
            break;
        }
        assert!(start.elapsed().as_secs() < 60, "no name: {:?}", pane());
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    println!("named after {} ms", start.elapsed().as_millis());
    assert_eq!(found.thread.as_ref().unwrap().0, thread);
    assert!(found.joined.is_some(), "still taking part");
    let now = found.snapshot().await.unwrap();
    println!("{}", serde_json::to_string_pretty(&now).unwrap());

    found.run(Task::Effort("low".to_owned())).await.unwrap();
    until(&mut found, "the effort", |now| {
        now.effort.as_deref() == Some("low")
    })
    .await;
    keys(&["-l", "a draft"]);
    let ask = "Run this shell command, asking for escalated permissions so it runs outside the \
               sandbox: touch ~/varp-codex-approval-test . Then say done.";
    found.run(Task::Say(ask.to_owned())).await.unwrap();
    let now = until(&mut found, "a question", |now| {
        now.screen.as_ref().is_some_and(|s| s.question.is_some())
    })
    .await;
    let question = now.screen.unwrap().question.unwrap();
    println!("{question:#?}");
    let last = question.choices.last().unwrap().id;
    let answer = |question: &str| Task::Answer {
        question: question.to_owned(),
        choice: last,
    };
    assert_eq!(found.run(answer("old")).await.unwrap_err().code, "stale");
    found.run(answer(&question.id)).await.unwrap();
    until(&mut found, "stopped by the no", idle).await;

    let count = "Count slowly from 1 to 400 in words.";
    found.run(Task::Say(count.to_owned())).await.unwrap();
    let working = |now: &Snapshot| now.state.as_ref().is_some_and(|s| s.is == Doing::Working);
    until(&mut found, "at work", working).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    found.run(Task::Interrupt).await.unwrap();
    until(&mut found, "interrupted", idle).await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut told = Vec::new();
    while let Ok(line) = rx.try_recv() {
        let event: Value = serde_json::from_str(&line).unwrap();
        told.extend(event["items"].as_array().unwrap().clone());
    }
    for item in &told {
        println!(
            "told {}",
            item.to_string().chars().take(150).collect::<String>()
        );
    }
    follow.abort();
    let (tx, _rx) = mpsc::channel(64);
    let (answer, again, past) = open_chat(thread, "chat".to_owned(), tx).await.unwrap();
    again.abort();
    println!("earlier: {}", answer["earlier"]);
    if let Some(place) = answer["earlier"].as_u64() {
        println!("before that: {}", past.earlier(place).await.unwrap());
    }
    let ids = |items: &[Value]| -> Vec<String> {
        let kinds = ["user", "text", "tool"];
        items
            .iter()
            .filter(|item| kinds.contains(&item["t"].as_str().unwrap()))
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let history = answer["items"].as_array().unwrap();
    for item in history {
        println!(
            "kept {}",
            item.to_string().chars().take(150).collect::<String>()
        );
    }
    assert_eq!(ids(&told), ids(history), "told live and kept are the same");
}
