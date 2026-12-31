//! What a client asks for, done with Claude Code's keys.
//!
//! The screen is read before a key is pressed and again after it: a key means
//! something else on every page, and a pane that is mirrored over a slow line
//! shows its answer late.

use std::time::{Duration, Instant};

use super::super::super::OpError;
use super::super::screen::{About, AnswerKind, Menu, Pane, Screen, Task, stale};
use super::read::{self, CURRENT, Rewind};

const ENTER: &[u8] = b"\r";
const ESCAPE: &[u8] = b"\x1b";
const BACKSPACE: &[u8] = b"\x7f";
const UP: &[u8] = b"\x1b[A";
const DOWN: &[u8] = b"\x1b[B";

/// Between two looks while something is waited for.
const LOOK: Duration = Duration::from_millis(30);

/// After text is typed, before Return: together they would count as pasted.
const TYPED: Duration = Duration::from_millis(150);

/// Escape is pressed again on a page that stays this long.
const ESCAPE_AGAIN: Duration = Duration::from_millis(700);

/// Entries of the rewind list that are walked at most.
const LONGEST_WALK: usize = 600;

pub(in super::super) async fn run(pane: &impl Pane, task: Task) -> Result<(), OpError> {
    match task {
        Task::Answer { question, choice } => answer(pane, &question, choice).await,
        Task::Interrupt => {
            if screen(pane).await?.activity.is_none() {
                return Err(stale());
            }
            pane.press(ESCAPE).await
        }
        Task::Restart { .. } => Err(OpError::not_found("the session in this pane is not known")),
        Task::Say(text) => say(pane, &text).await,
        Task::Model(id) => command(pane, "model", &id).await,
        Task::Effort(id) => command(pane, "effort", &id).await,
        Task::Connectors => {
            ready(pane).await?;
            enter(pane, "/mcp").await
        }
        Task::MenuPick { menu, item } => {
            let page = page(pane, &menu).await?;
            let from = page
                .selected
                .filter(|_| page.can_select)
                .ok_or_else(stale)?;
            if item >= page.items.len() {
                return Err(OpError::bad_request("item: the page has no such item"));
            }
            move_by(pane, item as i64 - from as i64).await?;
            // Return only once the marker is there. A long list may have moved
            // on under it, so the item is known by its name.
            let arrived = wait(pane, Duration::from_secs(2), |screen| {
                let now = screen.menu.filter(|now| now.title == page.title)?;
                let marked = now.items.get(now.selected?)?;
                (marked.name == page.items[item].name).then_some(())
            })
            .await?;
            arrived.ok_or_else(stale)?;
            pane.press(ENTER).await
        }
        Task::MenuPage { menu, down } => {
            let page = page(pane, &menu).await?;
            let from = page.selected.ok_or_else(stale)? as i64;
            let count = page.items.len() as i64;
            let step = (count - 1).max(1);
            move_by(
                pane,
                if down {
                    count - 1 - from + step
                } else {
                    -(from + step)
                },
            )
            .await
        }
        Task::MenuBack { menu } => {
            page(pane, &menu).await?;
            pane.press(ESCAPE).await
        }
        Task::MenuLeave => leave(pane).await,
        Task::Rewind { messages } => rewind(pane, &messages).await,
    }
}

pub(super) async fn screen(pane: &impl Pane) -> Result<Screen, OpError> {
    let (rows, cols) = pane.look().await?;
    Ok(read::screen(&rows, cols))
}

/// Looks until `wanted` finds what it looks for, or the time is over.
async fn wait<T>(
    pane: &impl Pane,
    within: Duration,
    wanted: impl Fn(Screen) -> Option<T>,
) -> Result<Option<T>, OpError> {
    let started = Instant::now();
    loop {
        if let Some(found) = wanted(screen(pane).await?) {
            return Ok(Some(found));
        }
        if started.elapsed() >= within {
            return Ok(None);
        }
        tokio::time::sleep(LOOK).await;
    }
}

async fn page(pane: &impl Pane, id: &str) -> Result<Menu, OpError> {
    screen(pane)
        .await?
        .menu
        .filter(|menu| menu.id == id)
        .ok_or_else(stale)
}

/// How long the program may take to say what became of a model that was asked
/// for: a far pane shows it late, and the account may have to be asked.
const ANSWERED_WITHIN: Duration = Duration::from_secs(8);

/// At its prompt, with nothing under way. (The prompt is there while the program works, too.)
pub(super) async fn at_rest(pane: &impl Pane) -> Result<(), OpError> {
    let now = screen(pane).await?;
    if now.ready && now.activity.is_none() {
        Ok(())
    } else {
        Err(OpError::new(
            "busy",
            "the agent is working or asks something",
        ))
    }
}

/// A model for many agents at once, the person having said yes to it for all
/// of them on the phone. One that works or asks something is left as it is (the
/// prompt is there while the program works, but a command typed then waits, and
/// its question comes up later with nobody to answer it). "Switch model?" is
/// answered yes, and nothing else is. Done only when the program says so.
pub(in super::super) async fn switch_model(pane: &impl Pane, value: &str) -> Result<(), OpError> {
    at_rest(pane).await?;
    let said = format!("/model {value}");
    let before = read::answers(&pane.look().await?.0, &said).len();
    command(pane, "model", value).await?;
    let started = Instant::now();
    let mut confirmed = false;
    loop {
        let (rows, _) = pane.look().await?;
        if !confirmed && read::asks_to_switch(&rows) {
            confirmed = true;
            pane.press(ENTER).await?;
        }
        let answers = read::answers(&rows, &said);
        let late = started.elapsed() >= ANSWERED_WITHIN;
        // One more than before, or, when an older one has moved off the screen
        // meanwhile, the last there is.
        if let Some(answer) = answers.last().filter(|_| answers.len() > before || late) {
            return if answer.starts_with("Set model to") {
                Ok(())
            } else {
                Err(OpError::new(
                    "refused",
                    answer.chars().take(200).collect::<String>(),
                ))
            };
        }
        if late {
            return Err(OpError::new(
                "unconfirmed",
                "the agent did not say that it switched",
            ));
        }
        tokio::time::sleep(LOOK).await;
    }
}

/// The longest message that is typed for somebody: what is longer goes into a file, and the
/// message says where it is.
pub(in super::super) const SAID_MOST: usize = 1200;

/// A message as it is typed: on one line.
fn one_line(text: &str) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// Sends a message for somebody who does not see the screen (another session, a script): only
/// while the agent is at its prompt and nothing stands in its input box. A phone types its
/// messages itself, as its person does.
async fn say(pane: &impl Pane, text: &str) -> Result<(), OpError> {
    let line = one_line(text);
    if line.is_empty() {
        return Err(OpError::bad_request("text: a message is needed"));
    }
    if line.chars().count() > SAID_MOST {
        return Err(OpError::bad_request(format!(
            "text: {SAID_MOST} characters at most; put more into a file and say where it is"
        )));
    }
    // A line that begins like a command of the agent's would be run as one.
    if line.starts_with('/') || line.starts_with('!') || line.starts_with('#') {
        return Err(OpError::bad_request(
            "text: a message does not begin with /, ! or #",
        ));
    }
    ready(pane).await?;
    enter(pane, &line).await
}

async fn ready(pane: &impl Pane) -> Result<(), OpError> {
    if screen(pane).await?.ready {
        Ok(())
    } else {
        Err(OpError::new("busy", "the agent is not at its prompt"))
    }
}

/// Sends a command. The program's input box may hold something that was
/// written on the Mac and not sent; a suggestion looks just like it, but goes
/// as soon as something is typed. So the box is read after typing: Return
/// follows only when the command stands there alone, else it is taken out.
pub(super) async fn enter(pane: &impl Pane, text: &str) -> Result<(), OpError> {
    pane.press(text.as_bytes()).await?;
    tokio::time::sleep(TYPED).await;
    let started = Instant::now();
    loop {
        let (rows, _) = pane.look().await?;
        if letters(&read::draft(&rows)) == letters(text) {
            return pane.press(ENTER).await;
        }
        if started.elapsed() > Duration::from_millis(1500) {
            break;
        }
        tokio::time::sleep(LOOK).await;
    }
    pane.press(&BACKSPACE.repeat(text.len())).await?;
    Err(OpError::new(
        "draft",
        "there is a message in the agent's input box that was not sent",
    ))
}

/// What is written, however the rows were broken.
fn letters(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// `/model opus`. The word comes from a client: one word, and nothing else.
async fn command(pane: &impl Pane, name: &str, value: &str) -> Result<(), OpError> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._[]".contains(c);
    // The one value of two words: what works on big tasks with many agents is
    // turned on as an effort, and off with this.
    let known = name == "effort" && value == "ultracode off";
    if value.len() > 100 || !(known || value.chars().all(plain)) {
        return Err(OpError::bad_request(format!("id: not a name of a {name}")));
    }
    ready(pane).await?;
    enter(pane, &format!("/{name} {value}")).await
}

/// Whether the question `id` stands on the screen right now.
pub(in super::super) async fn asks(pane: &impl Pane, id: &str) -> Result<bool, OpError> {
    let question = screen(pane).await?.question;
    Ok(question.is_some_and(|question| question.id == id))
}

pub(super) async fn answer(pane: &impl Pane, id: &str, choice: u32) -> Result<(), OpError> {
    let question = screen(pane)
        .await?
        .question
        .filter(|question| question.id == id)
        .ok_or_else(stale)?;
    let wanted = question
        .choices
        .iter()
        .find(|answer| answer.id == choice)
        .ok_or_else(|| OpError::bad_request("choice: the question has no such answer"))?;
    match question.about {
        // The number in front of an answer is the key that picks it.
        About::Step => pane.press(choice.to_string().as_bytes()).await,
        About::Model if wanted.kind == AnswerKind::Yes => pane.press(ENTER).await,
        About::Model => pane.press(b"n").await,
    }
}

async fn move_by(pane: &impl Pane, steps: i64) -> Result<(), OpError> {
    if steps == 0 {
        return Ok(());
    }
    let key = if steps > 0 { DOWN } else { UP };
    pane.press(&key.repeat(steps.unsigned_abs().min(200) as usize))
        .await
}

/// Escape, page by page, until the program is back at its prompt. At the
/// prompt Escape would mean something else, so it is pressed only while a
/// page is there.
pub(super) async fn leave(pane: &impl Pane) -> Result<(), OpError> {
    let started = Instant::now();
    let mut pressed: Option<(String, Instant)> = None;
    let mut seen = Instant::now();
    let mut any = false;
    while started.elapsed() < Duration::from_secs(6) {
        let screen = screen(pane).await?;
        if screen.ready && (any || started.elapsed() > Duration::from_millis(1500)) {
            return Ok(());
        }
        if let Some(menu) = screen.menu {
            (any, seen) = (true, Instant::now());
            let again = pressed
                .as_ref()
                .is_none_or(|(id, at)| *id != menu.id || at.elapsed() >= ESCAPE_AGAIN);
            if again {
                pane.press(ESCAPE).await?;
                pressed = Some((menu.id, Instant::now()));
            }
        } else if any && seen.elapsed() > Duration::from_millis(800) {
            // Something else is up (a sign-in): the terminal's to show.
            return Ok(());
        }
        tokio::time::sleep(LOOK).await;
    }
    Ok(())
}

async fn rewind(pane: &impl Pane, messages: &[String]) -> Result<(), OpError> {
    let now = screen(pane).await?;
    if !now.ready || now.activity.is_some() {
        return Err(OpError::new("busy", "the agent is busy"));
    }
    // A message that was stopped before its answer began is taken back by the
    // program itself: it stands in the input box and not in the list.
    let newest = messages.first();
    let taken_back = match newest {
        Some(newest) => take_out(pane, newest).await?,
        None => false,
    };
    let mut done = walk(pane, messages).await;
    if taken_back && matches!(done, Ok(false)) {
        back_to_prompt(pane).await?;
        if messages.len() == 1 {
            return Ok(());
        }
        done = walk(pane, &messages[1..]).await;
    }
    if !matches!(done, Ok(true)) {
        back_to_prompt(pane).await?;
        done?;
        return Err(OpError::not_found(
            "that message is not in the agent's rewind list",
        ));
    }
    // The program puts the message back into its own input box. The client
    // has it, so the box is emptied.
    tokio::time::sleep(Duration::from_millis(300)).await;
    if let Some(message) = messages.last() {
        take_out(pane, message).await?;
    }
    Ok(())
}

/// Empties the input box if it holds this message, and says whether it did:
/// Escape twice. In an empty box, which may show a suggestion, that would
/// open the rewind list.
async fn take_out(pane: &impl Pane, message: &str) -> Result<bool, OpError> {
    let (rows, _) = pane.look().await?;
    let start = |text: &str| -> String { letters(text).chars().take(12).collect() };
    let message = start(message);
    if message.is_empty() || start(&read::draft(&rows)) != message {
        return Ok(false);
    }
    pane.press(ESCAPE).await?;
    tokio::time::sleep(TYPED).await;
    pane.press(ESCAPE).await?;
    tokio::time::sleep(TYPED).await;
    Ok(true)
}

/// Out of whatever page is up.
async fn back_to_prompt(pane: &impl Pane) -> Result<(), OpError> {
    for _ in 0..6 {
        if screen(pane).await?.ready {
            break;
        }
        pane.press(ESCAPE).await?;
        tokio::time::sleep(Duration::from_millis(350)).await;
    }
    Ok(())
}

/// Through the rewind list from its end up to the last of `messages`, next to
/// those that were sent after it: the same words may have been sent often.
async fn walk(pane: &impl Pane, messages: &[String]) -> Result<bool, OpError> {
    enter(pane, "/rewind").await?;
    let Some((mut entry, mut before)) = list(pane, Duration::from_secs(4), None).await? else {
        return Ok(false);
    };
    let mut left = messages;
    for _ in 0..LONGEST_WALK {
        if entry != CURRENT
            && let Some(found) = left.iter().position(|m| read::stands_for(&entry, m))
        {
            left = &left[found + 1..];
            if left.is_empty() {
                return confirm(pane).await;
            }
        }
        pane.press(UP).await?;
        // The marker moves, or the list ends here.
        match list(pane, Duration::from_millis(900), Some(&before)).await? {
            Some((next, picture)) if next != CURRENT => (entry, before) = (next, picture),
            _ => break,
        }
    }
    Ok(false)
}

/// The list, once its picture differs from `before`.
async fn list(
    pane: &impl Pane,
    within: Duration,
    before: Option<&str>,
) -> Result<Option<(String, String)>, OpError> {
    wait_rewind(pane, within, |page| match page {
        Rewind::List { selected, picture } if before != Some(picture.as_str()) => {
            Some((selected, picture))
        }
        _ => None,
    })
    .await
}

async fn confirm(pane: &impl Pane) -> Result<bool, OpError> {
    pane.press(ENTER).await?;
    let number = wait_rewind(pane, Duration::from_secs(3), |page| match page {
        Rewind::Confirm { conversation, .. } => Some(conversation),
        Rewind::List { .. } => None,
    })
    .await?
    .flatten();
    let Some(number) = number else {
        return Ok(false);
    };
    pane.press(number.to_string().as_bytes()).await?;
    let back = wait(pane, Duration::from_secs(8), |screen| {
        screen.ready.then_some(())
    });
    Ok(back.await?.is_some())
}

async fn wait_rewind<T>(
    pane: &impl Pane,
    within: Duration,
    wanted: impl Fn(Rewind) -> Option<T>,
) -> Result<Option<T>, OpError> {
    let started = Instant::now();
    loop {
        let (rows, _) = pane.look().await?;
        if let Some(found) = read::rewind(&rows).and_then(&wanted) {
            return Ok(Some(found));
        }
        if started.elapsed() >= within {
            return Ok(None);
        }
        tokio::time::sleep(LOOK).await;
    }
}

#[cfg(test)]
#[path = "act_tests.rs"]
mod tests;
