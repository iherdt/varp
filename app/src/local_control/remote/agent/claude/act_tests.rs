use std::sync::Mutex;

use super::*;

/// A stand-in for the program: pages, and what a key does on each.
struct Fake(Mutex<State>);

struct State {
    page: Page,
    marker: usize,
    draft: String,
    pressed: Vec<String>,
    /// The conversation above the prompt, and what "/model" is answered with.
    above: String,
    reply: &'static str,
    asks: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Page {
    Prompt,
    /// At its prompt, and at work.
    Working,
    Switch,
    Question,
    Servers,
    Server,
    Rewind,
    Confirm,
}

const SENT: [&str; 4] = ["status?", "look at this", "/model opus", "status?"];
const SERVERS: [&str; 3] = ["tracker", "mailroom", "warehouse"];

impl Fake {
    fn at(page: Page) -> Self {
        Self(Mutex::new(State {
            page,
            marker: 0,
            draft: String::new(),
            pressed: Vec::new(),
            above: String::new(),
            reply: "Set model to Opus 5.6 and saved as your default for new sessions",
            asks: false,
        }))
    }

    fn page(&self) -> Page {
        self.0.lock().unwrap().page
    }

    fn pressed(&self) -> Vec<String> {
        self.0.lock().unwrap().pressed.clone()
    }

    async fn question(&self) -> String {
        screen(self).await.unwrap().question.unwrap().id
    }

    async fn menu(&self) -> String {
        screen(self).await.unwrap().menu.unwrap().id
    }
}

impl State {
    fn rows(&self) -> String {
        let list = |entries: &[&str]| -> String {
            let line = |(index, entry): (usize, &&str)| {
                let marker = if index == self.marker { '❯' } else { ' ' };
                format!("  {marker} {entry}\n")
            };
            entries.iter().enumerate().map(line).collect()
        };
        match self.page {
            Page::Prompt => format!(
                "{}────────────\n❯ {}\n────────────\n  ⏵⏵ plan mode on (shift+tab to cycle)",
                self.above, self.draft
            ),
            Page::Working => "✻ Lollygagging… (1m 47s · ↓ 2k tokens)\n────────────\n❯ \n────────────\n  ⏵⏵ plan mode on (shift+tab to cycle) · esc to interrupt".to_owned(),
            // The conversation above it shows words that stand under a prompt, too.
            Page::Switch => "● It says esc to interrupt there.\n▔▔▔▔▔▔▔▔▔▔▔▔\n  Switch model?\n  Your next response will be slower and use more tokens\n\n  This conversation is cached for the current model. Switching to Opus 5.6 means the full history gets re-read.\n\n  ❯ 1. Yes, switch to Opus 5.6\n    2. No, go back\n\n  enter to confirm · esc to cancel".to_owned(),
            Page::Question => "────────────\n Bash command\n  ls\n\n Go on?\n ❯ 1. Yes\n   2. No\n".to_owned(),
            Page::Servers => {
                let servers = SERVERS.map(|name| format!("✔ {name}    3 tools"));
                let servers: Vec<&str> = servers.iter().map(String::as_str).collect();
                format!("▔▔▔▔\n  MCP servers\n\n{}\n  enter to view · n to close", list(&servers))
            }
            Page::Server => format!(
                "▔▔▔▔\n  mailroom\n\n{}\n  enter to select · n to go back",
                list(&["Reconnect", "Back"])
            ),
            Page::Rewind => {
                let mut entries = SENT.to_vec();
                entries.push(CURRENT);
                format!("▔▔▔▔\n  Rewind\n\n{}\n  enter to continue · n to cancel", list(&entries))
            }
            Page::Confirm => "▔▔▔▔\n  Rewind\n\n  ❯ 1. Restore conversation\n    2. Never mind\n\n  enter to confirm · esc to go back".to_owned(),
        }
    }

    fn key(&mut self, key: &str) {
        let last = match self.page {
            Page::Servers => SERVERS.len() - 1,
            Page::Rewind => SENT.len(),
            _ => 1,
        };
        match (self.page, key) {
            (Page::Prompt, "\r") => match std::mem::take(&mut self.draft).as_str() {
                "/mcp" => (self.page, self.marker) = (Page::Servers, 0),
                "/rewind" => (self.page, self.marker) = (Page::Rewind, SENT.len()),
                said if said.starts_with("/model") => {
                    self.above.push_str(&format!("❯ {said}\n"));
                    if self.asks {
                        self.page = Page::Switch;
                    } else if !self.reply.is_empty() {
                        self.above.push_str(&format!(
                            "  ⎿  {}\n     settings.json pins Fable\n\n",
                            self.reply
                        ));
                    }
                }
                _ => {}
            },
            (Page::Prompt, "\x1b") => self.draft.clear(),
            (Page::Prompt, text) if text.starts_with('\x7f') => {
                self.draft.truncate(self.draft.len() - text.len());
            }
            (Page::Prompt, text) => self.draft.push_str(text),
            (Page::Question, "1" | "2") => self.page = Page::Prompt,
            (Page::Switch, "\r") => {
                self.page = Page::Prompt;
                self.above.push_str(&format!("  ⎿  {}\n\n", self.reply));
            }
            (Page::Servers, "\r") => (self.page, self.marker) = (Page::Server, 0),
            (Page::Server, "\x1b") => self.page = Page::Servers,
            (Page::Rewind, "\r") => self.page = Page::Confirm,
            (Page::Confirm, "1") => {
                self.page = Page::Prompt;
                self.draft = SENT[self.marker].to_owned();
            }
            (Page::Servers | Page::Rewind | Page::Confirm, "\x1b") => self.page = Page::Prompt,
            (_, "\x1b[A") => self.marker = self.marker.saturating_sub(1),
            (_, "\x1b[B") => self.marker = (self.marker + 1).min(last),
            _ => {}
        }
    }
}

impl Pane for Fake {
    async fn look(&self) -> Result<(Vec<String>, usize), OpError> {
        let rows = self.0.lock().unwrap().rows();
        Ok((rows.lines().map(str::to_owned).collect(), 80))
    }

    async fn press(&self, keys: &[u8]) -> Result<(), OpError> {
        let text = std::str::from_utf8(keys).unwrap();
        let mut state = self.0.lock().unwrap();
        state.pressed.push(text.to_owned());
        if text.starts_with("\x1b[") {
            for key in text.split_inclusive(['A', 'B']) {
                state.key(key);
            }
        } else {
            state.key(text);
        }
        Ok(())
    }
}

#[tokio::test]
async fn an_answer_is_given_to_the_question_that_was_seen() {
    let pane = Fake::at(Page::Question);
    let question = pane.question().await;
    let answer = |question: &str, choice| Task::Answer {
        question: question.to_owned(),
        choice,
    };
    assert_eq!(
        run(&pane, answer("another", 1)).await.unwrap_err().code,
        "stale"
    );
    assert_eq!(
        run(&pane, answer(&question, 3)).await.unwrap_err().code,
        "bad_request"
    );
    assert!(pane.pressed().is_empty());
    run(&pane, answer(&question, 2)).await.unwrap();
    assert_eq!(pane.pressed(), ["2"]);
    // Answered twice: at the prompt a 2 would be text.
    assert_eq!(
        run(&pane, answer(&question, 2)).await.unwrap_err().code,
        "stale"
    );
}

#[tokio::test]
async fn through_the_connectors_and_out_again() {
    let pane = Fake::at(Page::Prompt);
    run(&pane, Task::Connectors).await.unwrap();
    let menu = pane.menu().await;
    run(&pane, Task::MenuPick { menu, item: 1 }).await.unwrap();
    assert_eq!(pane.page(), Page::Server);
    let menu = pane.menu().await;
    run(&pane, Task::MenuBack { menu: menu.clone() })
        .await
        .unwrap();
    assert_eq!(pane.page(), Page::Servers);
    assert_eq!(
        run(&pane, Task::MenuBack { menu }).await.unwrap_err().code,
        "stale"
    );
    run(&pane, Task::MenuLeave).await.unwrap();
    assert_eq!(pane.page(), Page::Prompt);
}

#[tokio::test]
async fn back_to_the_right_one_of_equal_messages() {
    let pane = Fake::at(Page::Prompt);
    let sent = |messages: &[&str]| Task::Rewind {
        messages: messages.iter().map(|m| (*m).to_owned()).collect(),
    };
    run(
        &pane,
        sent(&["status?", "/model opus", "look at this", "status?"]),
    )
    .await
    .unwrap();
    assert_eq!(pane.page(), Page::Prompt);
    assert_eq!(pane.0.lock().unwrap().marker, 0);
    // What the program put into its box is gone.
    assert!(pane.0.lock().unwrap().draft.is_empty());

    let gone = run(&pane, sent(&["status?", "never sent"])).await;
    assert_eq!(gone.unwrap_err().code, "not_found");
    assert_eq!(pane.page(), Page::Prompt);
}

/// Written on the Mac and not sent: it stays as it is, and is not sent.
#[tokio::test]
async fn a_draft_is_never_sent_along() {
    for task in [
        Task::Connectors,
        Task::Model("opus".to_owned()),
        Task::Rewind {
            messages: vec!["status?".to_owned()],
        },
    ] {
        let pane = Fake::at(Page::Prompt);
        pane.0.lock().unwrap().draft = "not yet ".to_owned();
        assert_eq!(run(&pane, task).await.unwrap_err().code, "draft");
        assert_eq!(pane.0.lock().unwrap().draft, "not yet ");
        assert!(!pane.pressed().contains(&"\r".to_owned()));
    }
}

/// Stopped before its answer began, a message stands in the box again.
#[tokio::test]
async fn a_message_that_was_taken_back_is_not_sent_again() {
    let sent = |messages: &[&str]| Task::Rewind {
        messages: messages.iter().map(|m| (*m).to_owned()).collect(),
    };
    let pane = Fake::at(Page::Prompt);
    pane.0.lock().unwrap().draft = "a story".to_owned();
    run(&pane, sent(&["a story"])).await.unwrap();
    assert_eq!(pane.page(), Page::Prompt);
    assert!(pane.0.lock().unwrap().draft.is_empty());

    pane.0.lock().unwrap().draft = "a story".to_owned();
    run(
        &pane,
        sent(&["a story", "status?", "/model opus", "look at this"]),
    )
    .await
    .unwrap();
    assert_eq!(pane.0.lock().unwrap().marker, 1);
    assert!(pane.0.lock().unwrap().draft.is_empty());
}

#[tokio::test]
async fn only_one_word_becomes_a_command() {
    let pane = Fake::at(Page::Prompt);
    for bad in ["opus\r/exit", "opus; ls", "a b"] {
        let refused = run(&pane, Task::Model(bad.to_owned())).await;
        assert_eq!(refused.unwrap_err().code, "bad_request");
    }
    assert!(pane.pressed().is_empty());
    run(&pane, Task::Effort("xhigh".to_owned())).await.unwrap();
    assert_eq!(pane.pressed(), ["/effort xhigh", "\r"]);
    assert_eq!(
        run(&Fake::at(Page::Question), Task::Model("opus".to_owned()))
            .await
            .unwrap_err()
            .code,
        "busy"
    );
}

/// A pane of a tmux server of its own, for the tests by hand.
struct Tmux(String);

impl Tmux {
    fn run(&self, args: &[&str]) -> String {
        let out = std::process::Command::new("/opt/homebrew/bin/tmux")
            .env_remove("TMUX")
            .args(["-L", &self.0])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Pane for Tmux {
    async fn look(&self) -> Result<(Vec<String>, usize), OpError> {
        let rows = self.run(&["capture-pane", "-p"]);
        let cols = self.run(&["display-message", "-p", "#{pane_width}"]);
        let rows = rows.lines().map(str::to_owned).collect();
        Ok((rows, cols.trim().parse().unwrap()))
    }

    async fn press(&self, keys: &[u8]) -> Result<(), OpError> {
        let keys: Vec<String> = keys.iter().map(|key| format!("{key:02x}")).collect();
        let mut args = vec!["send-keys", "-H"];
        args.extend(keys.iter().map(String::as_str));
        self.run(&args);
        Ok(())
    }
}

/// By hand, against a real session in a tmux server of its own:
/// `AGENT_TMUX=<socket name> AGENT_DO='{"do": "connectors"}' cargo test -p warp --lib -- --ignored
/// --nocapture a_real_session`. Without `AGENT_DO` it only says what is on screen.
#[tokio::test]
#[ignore = "needs a session in a tmux server of its own"]
async fn a_real_session() {
    let pane = Tmux(std::env::var("AGENT_TMUX").unwrap());
    if let Ok(task) = std::env::var("AGENT_DO") {
        let mut task: serde_json::Value = serde_json::from_str(&task).unwrap();
        // The id of what is on screen now.
        let now = screen(&pane).await.unwrap();
        if let Some(menu) = now.menu {
            task["menu"] = menu.id.into();
        }
        if let Some(question) = now.question {
            task["question"] = question.id.into();
        }
        let started = Instant::now();
        let done = run(&pane, Task::from_args(&task).unwrap()).await;
        println!("{done:?} after {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    let now = screen(&pane).await.unwrap();
    println!("{}", serde_json::to_string_pretty(&now).unwrap());
    let (rows, _) = pane.look().await.unwrap();
    println!(
        "rewind {:?}\ndraft {:?}",
        read::rewind(&rows),
        read::draft(&rows)
    );
}

/// Many at once from the phone: one that works, or asks something, is not typed into.
#[tokio::test]
async fn a_model_for_many_leaves_a_working_agent_alone() {
    for page in [Page::Working, Page::Question, Page::Switch] {
        let pane = Fake::at(page);
        assert_eq!(switch_model(&pane, "opus").await.unwrap_err().code, "busy");
        assert!(pane.pressed().is_empty());
    }
}

#[tokio::test]
async fn a_model_for_many_is_confirmed_and_read_back() {
    let pane = Fake::at(Page::Prompt);
    pane.0.lock().unwrap().asks = true;
    switch_model(&pane, "claude-opus-5-6").await.unwrap();
    assert_eq!(pane.pressed(), ["/model claude-opus-5-6", "\r", "\r"]);
    // Not asked: one Return. The answer to the same command before does not count.
    let pane = Fake::at(Page::Prompt);
    switch_model(&pane, "opus").await.unwrap();
    pane.0.lock().unwrap().reply =
        "Model 'opus' is not available. Your organization restricts model selection.";
    let refused = switch_model(&pane, "opus").await.unwrap_err();
    assert_eq!(refused.code, "refused");
    assert!(refused.message.starts_with("Model 'opus' is not available"));
    assert_eq!(pane.pressed().len(), 4);
}

#[tokio::test]
async fn a_model_nobody_confirms_is_not_called_done() {
    let pane = Fake::at(Page::Prompt);
    pane.0.lock().unwrap().reply = "";
    let silent = tokio::time::timeout(Duration::from_secs(60), switch_model(&pane, "opus"));
    // The clock of the wait is the real one: it ends by itself.
    assert_eq!(silent.await.unwrap().unwrap_err().code, "unconfirmed");
}

#[tokio::test]
async fn a_message_for_somebody_is_typed_at_the_free_prompt() {
    let pane = Fake::at(Page::Prompt);
    run(
        &pane,
        Task::Say("[Varp, from FERN] the build\n is  green".to_owned()),
    )
    .await
    .unwrap();
    // On one line, then Return by itself.
    assert_eq!(
        pane.pressed(),
        ["[Varp, from FERN] the build is green", "\r"]
    );
}

#[tokio::test]
async fn the_words_for_a_lead_are_a_message_that_can_be_typed() {
    use super::super::super::screen::LEAD;
    let asked = Task::from_args(&serde_json::json!({ "do": "lead" })).unwrap();
    assert!(matches!(&asked, Task::Say(text) if text == LEAD));
    assert!(LEAD.chars().count() <= SAID_MOST && !LEAD.contains('\n'));
    // Its agents run inside it: a part of the work gets no tab and no session.
    assert!(LEAD.contains("Never open a tab or start a session for a part"));
    let pane = Fake::at(Page::Prompt);
    run(&pane, asked).await.unwrap();
    assert_eq!(pane.pressed(), [LEAD, "\r"]);
}

#[tokio::test]
async fn the_words_that_end_a_lead_are_a_message_that_can_be_typed() {
    use super::super::super::screen::UNLEAD;
    let asked = Task::from_args(&serde_json::json!({ "do": "unlead" })).unwrap();
    assert!(matches!(&asked, Task::Say(text) if text == UNLEAD));
    assert!(UNLEAD.chars().count() <= SAID_MOST && !UNLEAD.contains('\n'));
    assert_eq!(
        UNLEAD,
        "From now on you no longer lead: do the work yourself again, and start agents only \
         where I ask for them."
    );
    let pane = Fake::at(Page::Prompt);
    run(&pane, asked).await.unwrap();
    assert_eq!(pane.pressed(), [UNLEAD, "\r"]);

    // Like any message: not into what somebody wrote, and not while the agent asks.
    let pane = Fake::at(Page::Prompt);
    pane.0.lock().unwrap().draft = "half a thought".to_owned();
    let asked = || Task::from_args(&serde_json::json!({ "do": "unlead" })).unwrap();
    assert_eq!(run(&pane, asked()).await.unwrap_err().code, "draft");
    let pane = Fake::at(Page::Question);
    assert_eq!(run(&pane, asked()).await.unwrap_err().code, "busy");
    assert!(pane.pressed().is_empty());
}

#[tokio::test]
async fn a_message_is_not_typed_into_what_somebody_wrote() {
    let pane = Fake::at(Page::Prompt);
    pane.0.lock().unwrap().draft = "half a thought".to_owned();
    let refused = run(&pane, Task::Say("status?".to_owned()))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "draft");
    // What stood there stands there again, and nothing was sent.
    assert_eq!(pane.0.lock().unwrap().draft, "half a thought");
    assert!(!pane.pressed().contains(&"\r".to_owned()));
}

#[tokio::test]
async fn a_message_that_is_not_one_is_refused_before_a_key() {
    let pane = Fake::at(Page::Prompt);
    for text in [
        "/model opus",
        "!rm -r x",
        "# remember",
        " \n ",
        &"x".repeat(SAID_MOST + 1),
    ] {
        let refused = run(&pane, Task::Say(text.to_owned())).await.unwrap_err();
        assert_eq!(refused.code, "bad_request", "{text:.20}");
    }
    assert!(pane.pressed().is_empty());

    // A question is not answered with it.
    let pane = Fake::at(Page::Question);
    let refused = run(&pane, Task::Say("status?".to_owned()))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "busy");
    assert!(pane.pressed().is_empty());
}
