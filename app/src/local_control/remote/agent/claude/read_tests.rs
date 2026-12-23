use super::*;

/// Screens as Claude Code 2.1 draws them, with made-up names.
macro_rules! rows {
    ($name:literal) => {
        rows_of(include_str!(concat!("screens/", $name, ".txt")))
    };
}

fn rows_of(text: &str) -> Vec<String> {
    text.lines().map(str::to_owned).collect()
}

fn question(rows: &[String], cols: usize) -> Question {
    let screen = screen(rows, cols);
    assert!(!screen.ready && screen.menu.is_none());
    screen.question.expect("a question")
}

fn page(rows: &[String]) -> Menu {
    let screen = screen(rows, 49);
    assert!(!screen.ready && screen.question.is_none());
    screen.menu.expect("a page")
}

fn names(menu: &Menu) -> Vec<&str> {
    menu.items.iter().map(|item| item.name.as_str()).collect()
}

#[test]
fn a_tool_question_at_phone_width() {
    let found = question(&rows!("connector_tool"), 80);
    assert_eq!(found.title, "Tool use");
    assert_eq!(found.text, "Do you want to proceed?");
    let choices: Vec<_> = found
        .choices
        .iter()
        .map(|choice| (choice.id, choice.text.as_str(), choice.kind))
        .collect();
    assert_eq!(
        choices,
        [
            (1, "Yes", AnswerKind::Yes),
            (
                2,
                "Yes, and don't ask again for this tool in this project",
                AnswerKind::Yes
            ),
            (3, "No", AnswerKind::No),
        ]
    );
    assert_eq!(found.selected, 1);
    assert_eq!(
        found.details[..3],
        ["demo-notes — Notes.Search Tool: (MCP)", "", "tasks:"]
    );
    assert!(found.details.iter().any(|row| row == "top_k: 2"));
    assert!(!found.details.iter().any(|row| row.contains("ctrl+o")));
}

#[test]
fn a_command_an_edit_and_a_new_file() {
    let command = question(&rows!("command"), 80);
    assert_eq!(command.title, "Bash command");
    assert_eq!(
        command.details,
        ["tail -50 build.log", "Read the end of the build log"]
    );
    assert_eq!(command.selected, 2);

    let edit = question(&rows!("edit"), 80);
    assert_eq!(edit.title, "Edit file");
    assert_eq!(edit.text, "Do you want to make this edit to build.sh?");
    assert_eq!(
        edit.choices[1].text,
        "Yes, allow all edits during this session"
    );
    assert_eq!(edit.details[0], "script/build.sh");

    let long = question(&rows!("long_command"), 120);
    assert_eq!(
        long.details,
        [
            "Write the current Unix timestamp to a file",
            "",
            "date +%s > /private/tmp/demo/zz-ask.txt"
        ]
    );
    assert_eq!(long.choices.len(), 4);

    let file = question(&rows!("new_file"), 110);
    assert_eq!(file.title, "Create file");
    assert_eq!(
        file.details,
        [
            "../../../private/tmp/demo/zzask/zz-write.txt",
            "",
            " 1 hello",
            " 2 world"
        ]
    );
    assert!(
        file.choices[1].text.ends_with(
            "this session; Yes allow access to /private/tmp/demo/zzask for this session"
        )
    );
}

#[test]
fn rows_broken_by_the_width_are_joined() {
    let found = question(&rows!("broken_rows"), 46);
    assert_eq!(
        found.details,
        [
            "Write the current date to a file",
            "",
            "date > /private/tmp/demo-501/s/510175627809/scratchpad/zzask/zz-ask-one.txt"
        ]
    );
    assert_eq!(
        found.choices[1].text,
        "Yes, and always allow access to \
         /private/tmp/demo-501/s/510175627809/scratchpad/zzask from this project"
    );
}

#[test]
fn the_same_question_has_the_same_id() {
    let rows = rows!("command");
    let first = question(&rows, 80);
    let moved: Vec<String> = rows
        .iter()
        .map(|row| match row.trim_start() {
            text if text.starts_with("1. Yes") => row.replace("  1.", "❯ 1."),
            text if text.starts_with("❯ 2.") => row.replace("❯ 2.", "  2."),
            _ => row.clone(),
        })
        .collect();
    let second = question(&moved, 80);
    assert_eq!((first.selected, second.selected), (2, 1));
    assert_eq!(first.id, second.id);
    let other: Vec<String> = rows.iter().map(|row| row.replace("-50", "-60")).collect();
    assert_ne!(question(&other, 80).id, first.id);
}

#[test]
fn what_is_no_question() {
    let answer = screen(&rows!("list_in_an_answer"), 80);
    assert!(answer.ready && answer.question.is_none());
    for rows in [rows!("select_model"), rows!("boxes")] {
        assert_eq!(screen(&rows, 80), Screen::default());
    }
}

#[test]
fn words_of_the_conversation_do_not_hide_a_question() {
    let mut rows = vec!["● The line says: esc to interrupt".to_owned()];
    rows.extend(rows!("command"));
    assert_eq!(question(&rows, 80).title, "Bash command");
}

#[test]
fn the_question_about_the_model() {
    let mut rows = rows!("switch");
    rows.insert(
        2,
        "  Switching to Opus 5.5 means the history is read again.".to_owned(),
    );
    let found = question(&rows, 80);
    assert_eq!(found.about, About::Model);
    assert_eq!(found.text, "Switch to Opus 5.5?");
}

#[test]
fn the_question_before_ending_with_work_running() {
    let found = question(&rows!("background_work"), 80);
    assert_eq!(found.about, About::Step);
    assert_eq!(found.title, "Background work is running");
    assert_eq!(
        found.details,
        [
            "The following will stop when you exit:",
            "",
            "shell · Archive and upload build 37, then set its test no…"
        ]
    );
    assert_eq!(
        found
            .choices
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        ["Exit and stop tasks", "Move to background and exit", "Stay"]
    );
    assert_eq!(found.choices[2].kind, AnswerKind::No);
    assert_eq!(found.selected, 1);
}

#[test]
fn the_list_of_servers() {
    let menu = page(&rows!("servers"));
    assert_eq!(menu.root, Some("connectors"));
    assert_eq!(menu.subtitle, "7 servers");
    assert_eq!(
        names(&menu),
        [
            "tracker",
            "mailroom",
            "warehouse",
            "claude.ai Notes",
            "claude.ai Suite",
            "plugin:some-platform:doc…",
            "browser"
        ]
    );
    let item = &menu.items[4];
    assert_eq!(
        (item.status, item.detail.as_str(), item.group.as_str()),
        (Some(Mark::Warning), "needs sign-in", "claude.ai")
    );
    assert_eq!(
        menu.items[0].group,
        "Project MCPs (/Users/me/project/.mcp.json)"
    );
    assert_eq!(menu.items[1].status, Some(Mark::Failed));
    assert_eq!(menu.selected, Some(1));
    assert!(menu.can_select && menu.fields.is_empty());
}

#[test]
fn a_servers_page_with_values_that_wrap() {
    let menu = page(&rows!("server"));
    assert_eq!((menu.title.as_str(), menu.root), ("mailroom", None));
    let values: Vec<_> = menu
        .fields
        .iter()
        .map(|field| (field.label.as_str(), field.value.as_str(), field.status))
        .collect();
    assert_eq!(
        values,
        [
            ("Status", "failed", Some(Mark::Failed)),
            (
                "Issue",
                r#"Error POSTing to endpoint: {"type":"https://developers.example.com/support","title":"Error 1033"}"#,
                None
            ),
            ("Auth", "not authenticated", Some(Mark::Off)),
            ("URL", "https://mail.example.com/room/mcp", None),
            ("Config location", "/Users/me/project/.mcp.json", None),
        ]
    );
    assert_eq!(
        names(&menu),
        [
            "Authenticate",
            "Reconnect",
            "Disable in this project",
            "Back"
        ]
    );
    assert_eq!(menu.selected, Some(1));
}

#[test]
fn a_long_list_and_one_tool() {
    let menu = page(&rows!("tools"));
    assert_eq!(
        names(&menu),
        ["Mail.ListThreads", "Mail.ReplyToEmail", "Mail.DeleteLabel"]
    );
    assert_eq!(menu.items[2].detail, "destructive");
    assert_eq!((menu.more_above, menu.more_below), (12, 64));

    let menu = page(&rows!("tool"));
    assert!(menu.items.is_empty() && !menu.can_select);
    assert_eq!(menu.fields[2].value, "open-world");
    assert_eq!(
        menu.text,
        [
            Block::Heading("Description".to_owned()),
            Block::Paragraph("Add an existing remote server to the current project.".to_owned()),
            Block::Paragraph(
                "The server must already be running and accessible at the given URI.".to_owned()
            ),
            Block::Heading("Parameters".to_owned()),
            Block::Bullet(
                "server_id (required): string · Unique identifier for the server".to_owned()
            ),
            Block::Bullet("uri (required): string · The base URL".to_owned()),
        ]
    );
}

#[test]
fn the_rewind_pages() {
    let rows = rows!("rewind");
    let Some(Rewind::List { selected, .. }) = rewind(&rows) else {
        panic!("no list")
    };
    assert_eq!(selected, "Answer with just the word five…");
    assert_eq!(screen(&rows, 46), Screen::default());
    let rows = rows!("rewind_confirm");
    assert_eq!(
        rewind(&rows),
        Some(Rewind::Confirm {
            conversation: Some(1),
            message: "Answer with just the word: two".to_owned()
        })
    );
    assert_eq!(screen(&rows, 60), Screen::default());
}

#[test]
fn an_entry_stands_for_its_message() {
    let long = "Answer with just the word four, and ignore this long tail";
    assert!(stands_for("Answer with just the word four, and…", long));
    assert!(stands_for(
        "Answer with five…",
        "Answer with five\nand more"
    ));
    assert!(stands_for("status?", "status?"));
    assert!(!stands_for("status?", "status? and more"));
    assert!(!stands_for("…", "anything"));
}

#[test]
fn the_prompt_and_what_stands_in_it() {
    let text = "\
✻ Pondering… (1m 12s · ↓ 2.1k tokens)

──────────────────────────────── FERN ─
❯ half a
  thought
─────────────────────────────────────
  Opus 5.5  High
  ⏵⏵ bypass permissions on (shift+tab to cycle)";
    let rows = rows_of(text);
    let now = screen(&rows, 60);
    assert!(now.ready);
    assert_eq!(now.activity.as_deref(), Some("Pondering… 1m 12s"));
    // Claude Code's own "Warping" is Varping in Varp.
    let warping = rows_of(&text.replace("Pondering", "Warping"));
    assert_eq!(
        screen(&warping, 60).activity.as_deref(),
        Some("Varping… 1m 12s")
    );
    let warped = rows_of(&text.replace("Pondering", "Warped"));
    assert_eq!(
        screen(&warped, 60).activity.as_deref(),
        Some("Varped… 1m 12s")
    );
    assert_eq!(draft(&rows), "half a thought");
    assert_eq!(draft(&rows!("prompt")), "");
}

#[test]
fn a_draft_under_a_long_name() {
    let rows = "  text\n─────────── ASessionWithALongNameOfItsOwn ─\n❯ not\n  yet\n────────────────────────────────────────\n  ⏵⏵ auto mode on (shift+tab to cycle)";
    let rows: Vec<String> = rows.lines().map(str::to_owned).collect();
    assert_eq!(draft(&rows), "not yet");
}

#[test]
fn a_question_of_the_agents_own() {
    let found = question(&rows!("ask_own"), 46);
    assert_eq!(found.title, "Ask · Banner test");
    assert_eq!(
        found.text,
        "Second banner test: pick either one (in the app is fine)."
    );
    let choices: Vec<_> = found
        .choices
        .iter()
        .map(|choice| (choice.id, choice.text.as_str()))
        .collect();
    assert_eq!(
        choices,
        [(1, "Red · First choice."), (2, "Yellow · Second choice.")]
    );
    assert_eq!(found.selected, 1);
}

/// As it stands right after a session was started in a newer version.
#[test]
fn the_prompt_under_the_word_of_an_update() {
    let rows = rows_of(
        "⏺ ok\n────────────\n❯ \n────────────\n  [STUDIO] Haiku 5.5  Low\n  • updated to 2.1.355 · /changelog · ↓ to see all",
    );
    let screen = screen(&rows, 80);
    assert!(screen.ready && screen.question.is_none() && screen.menu.is_none());
}

/// One key away from an empty prompt is the list of background sessions. It looks like a prompt,
/// and every line typed there begins another session. (Claude Code 2.1.355, at the widths of a
/// whole pane, of half of one and of a phone.)
#[test]
fn the_list_of_agents_is_no_prompt() {
    let rows = |hints: &str| {
        [
            "  Working (1)",
            "❯ describe a task for a new session",
            "──────────────",
            hints,
            "",
        ]
        .map(str::to_owned)
    };
    for hints in [
        "  ⏵⏵ auto mode · enter to return · space to reply · ctrl+x to remove · ? for shortcuts",
        "  enter to open · space to reply · ctrl+x to remove · ? for shortcuts",
        "  enter to open · space to reply · ? for shortcuts",
        "  enter to open · ? for shortcuts",
        "  ⏵⏵ auto mode · enter to return · ? for shortcuts",
        "  ⏵⏵ auto mode · enter to return",
    ] {
        assert!(!at_prompt(&rows(hints)), "{hints}");
    }
    for hints in [
        "  ? for shortcuts",
        "  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
        "  esc to interrupt · ← for agents",
    ] {
        assert!(at_prompt(&rows(hints)), "{hints}");
    }
    // What somebody writes about it further up is no line of hints.
    let mut talked_about: Vec<String> = vec!["  enter to open · ? for shortcuts".to_owned()];
    talked_about.extend(rows("  ? for shortcuts"));
    assert!(at_prompt(&talked_about));
}
