//! Claude Code's screen, read row by row.
//!
//! Everything here follows the picture the program draws. What it does not
//! understand is left out, and the client shows the terminal instead.

use std::sync::LazyLock;

use regex::Regex;

use super::super::screen::{
    About, Answer, AnswerKind, Block, Field, Item, Mark, Menu, Question, Screen, id_of,
};

macro_rules! pattern {
    ($name:ident, $text:literal) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($text).expect("a valid regex"));
    };
}

pattern!(
    MODE_LINE,
    r"^\s*\S+ (manual mode|plan mode|auto mode|accept edits|auto-accept edits|bypass permissions) on\b"
);
// For a moment after a start in a new version, in the place of the hints.
pattern!(UPDATED, r"^\s*\S+ updated to \d+\.\d+\.\d+ ");
pattern!(
    SPINNER,
    r"^\S+ ([A-Za-z][A-Za-z' -]*…) \((\d+[hms](?: \d+[ms]){0,2})"
);
pattern!(LEAVES, r"(^|\s)(n|esc|Esc) to (close|go back)");
pattern!(MORE, r"^([↑↓]) (\d+) more");
pattern!(
    NAMED_VALUE,
    r"^(\s*)([A-Za-z][A-Za-z ]{0,24}):(\s{2,})(\S.*)$"
);
pattern!(NUMBERED, r"^(\s*)(❯\s*)?(\d)\.\s+(\S.*)$");
pattern!(KEY_HINT, r"^\((ctrl|shift|alt|tab|esc)\+?\S* to [^)]*\)$");
pattern!(
    KEY_AT_END,
    r"\s*\((shift\+tab|tab|esc|enter|ctrl\+\w)\)\s*$"
);
pattern!(SWITCHING_TO, r"Switching to (.+?) means");
pattern!(YES_SWITCH_TO, r"Yes, switch to (\S+( \d[\d.]*)?)");
pattern!(AGO, r"^\(.* ago\)$");
pattern!(GAP, r"\s{2,}");

/// What the rows say. `cols` is the width of the pane.
pub(super) fn screen(rows: &[String], cols: usize) -> Screen {
    let rows: Vec<String> = rows
        .iter()
        .map(|row| row.replace('\0', " ").trim_end().to_owned())
        .collect();
    // A question or a page is known by how it ends, so text of the conversation
    // above it that looks like the line of hints does not hide it.
    let mut screen = Screen::default();
    if rewind(&rows).is_some() {
        return screen;
    }
    if let Some(question) = background_work(&rows) {
        screen.question = Some(question);
        return screen;
    }
    screen.question = step(&rows, cols);
    screen.menu = menu(&rows, cols);
    if screen.question.is_some() || screen.menu.is_some() {
        return screen;
    }
    if at_prompt(&rows) {
        screen.ready = true;
        screen.activity = activity(&rows);
    } else {
        screen.question = model_switch(&rows);
    }
    screen
}

/// Whether this is the list of Claude Code's background sessions, one key away from an empty
/// prompt. It has a prompt and a line of hints of its own, but what is typed there begins another
/// session. The hints: `⏵⏵ auto mode · enter to return · … · ? for shortcuts`, or fewer of them
/// in a narrow pane.
fn lists_agents(rows: &[String]) -> bool {
    let last = rows
        .iter()
        .rev()
        .filter(|row| !row.trim().is_empty())
        .take(3);
    let hints = |row: &&String| {
        row.contains("enter to ")
            && ["? for shortcuts", "ctrl+x to ", "⏵⏵"]
                .iter()
                .any(|hint| row.contains(hint))
    };
    last.into_iter().any(|row| hints(&row))
}

/// The program draws a line of hints under its prompt, and only there.
pub(super) fn at_prompt(rows: &[String]) -> bool {
    !lists_agents(rows)
        && rows.iter().any(|row| {
            // A narrow pane drops the "(shift+tab to cycle)" of the mode line.
            row.contains("shift+tab to cycle")
                || row.contains("? for shortcuts")
                || row.contains("esc to interrupt")
                || MODE_LINE.is_match(row)
                || UPDATED.is_match(row)
        })
}

fn activity(rows: &[String]) -> Option<String> {
    let spinner = rows.iter().rev().find_map(|row| {
        let found = SPINNER.captures(row.trim())?;
        // Claude Code's own words while it works: in Varp, Warping is
        // Varping, and so is any other word that starts with Warp.
        let word = match found[1].strip_prefix("Warp") {
            Some(rest) => format!("Varp{rest}"),
            None => found[1].to_owned(),
        };
        Some(format!("{} {}", word, &found[2]))
    });
    spinner.or_else(|| {
        rows.iter()
            .any(|row| row.contains("esc to interrupt"))
            .then(|| "Working…".to_owned())
    })
}

/// What stands in the program's own input box: the rows between the two
/// rules above its status line.
pub(super) fn draft(rows: &[String]) -> String {
    // The upper one carries the session's name, which may fill half of it.
    let rule = |row: &String| {
        let row = row.trim();
        row.chars().count() >= 10 && row.starts_with("──") && row.ends_with('─')
    };
    let Some(lower) = rows.iter().rposition(rule) else {
        return String::new();
    };
    let Some(upper) = rows[..lower].iter().rposition(rule) else {
        return String::new();
    };
    let inside: Vec<&str> = rows[upper + 1..lower]
        .iter()
        .map(|row| row.trim())
        .collect();
    match inside.join(" ").strip_prefix('❯') {
        Some(text) => text.trim().to_owned(),
        None => String::new(),
    }
}

/// What the program printed under each `said` ("/model opus") in the
/// conversation, oldest first.
pub(super) fn answers(rows: &[String], said: &str) -> Vec<String> {
    let mut found = Vec::new();
    for (at, row) in rows.iter().enumerate() {
        if row.trim().strip_prefix('❯').map(str::trim) != Some(said) {
            continue;
        }
        let mut under = rows[at + 1..].iter().map(|row| row.trim());
        if let Some(first) = under.next().and_then(|row| row.strip_prefix('⎿')) {
            let rest =
                under.take_while(|row| !row.is_empty() && !row.starts_with(['❯', '●', '⎿', '─']));
            let words: Vec<&str> = std::iter::once(first.trim()).chain(rest).collect();
            found.push(words.join(" "));
        }
    }
    found
}

/// "Switch model?" stands in the panel at the bottom of the screen. Only the
/// panel is read: the conversation above it may show anything.
pub(super) fn asks_to_switch(rows: &[String]) -> bool {
    rows.iter()
        .rposition(|row| row.trim().starts_with('▔'))
        .is_some_and(|top| model_switch(&rows[top..]).is_some())
}

/// "Switch model?", which the program asks before it changes the model of a
/// conversation that is cached for another one.
fn model_switch(rows: &[String]) -> Option<Question> {
    let rows: Vec<&str> = rows.iter().map(|row| row.trim()).collect();
    if !rows.iter().any(|row| row.starts_with("Switch model?"))
        || !rows.iter().any(|row| row.contains("enter to confirm"))
    {
        return None;
    }
    let all = rows.join(" ");
    let name = SWITCHING_TO
        .captures(&all)
        .or_else(|| YES_SWITCH_TO.captures(&all))
        .map_or("the new model".to_owned(), |found| found[1].to_owned());
    let answer = |id, text: &str, kind| Answer {
        id,
        text: text.to_owned(),
        kind,
    };
    Some(asked(Question {
        id: String::new(),
        about: About::Model,
        title: String::new(),
        details: vec![
            "This conversation is cached for the current model. After the switch the full history \
             is read again, so the next answer is slower and uses more tokens."
                .to_owned(),
        ],
        text: format!("Switch to {name}?"),
        choices: vec![
            answer(1, "Switch", AnswerKind::Yes),
            answer(2, "Go back", AnswerKind::No),
        ],
        selected: 1,
    }))
}

/// "Background work is running", which the program asks when it is to end while
/// shells or agents it started still run: it says no question, only what stops.
fn background_work(rows: &[String]) -> Option<Question> {
    let top = rows
        .iter()
        .rposition(|row| row.trim() == "Background work is running")?;
    let rest = &rows[top + 1..];
    if !rest.iter().any(|row| row.contains("enter to confirm")) {
        return None;
    }
    let first = rest
        .iter()
        .position(|row| NUMBERED.captures(row).is_some_and(|found| &found[3] == "1"))?;
    let mut choices: Vec<(String, bool)> = Vec::new();
    for row in &rest[first..] {
        match NUMBERED.captures(row) {
            Some(entry) if entry[3].parse() == Ok(choices.len() + 1) => {
                choices.push((entry[4].trim().to_owned(), entry.get(2).is_some()));
            }
            _ => break,
        }
    }
    if choices.len() < 2 {
        return None;
    }
    let mut details: Vec<String> = Vec::new();
    for row in &rest[..first] {
        let text = row.trim();
        match details.last_mut() {
            _ if text.is_empty() => {
                if details.last().is_some_and(|last| !last.is_empty()) {
                    details.push(String::new());
                }
            }
            // A row that goes on under the one before, indented.
            Some(last) if !last.is_empty() && indent(row) > 4 => {
                last.push(' ');
                last.push_str(text);
            }
            _ => details.push(text.to_owned()),
        }
    }
    while details.last().is_some_and(String::is_empty) {
        details.pop();
    }
    let selected = choices
        .iter()
        .position(|(_, marked)| *marked)
        .map_or(1, |index| index as u32 + 1);
    Some(asked(Question {
        id: String::new(),
        about: About::Step,
        title: "Background work is running".to_owned(),
        details,
        text: "End the session anyway?".to_owned(),
        choices: choices
            .into_iter()
            .enumerate()
            .map(|(index, (text, _))| Answer {
                id: index as u32 + 1,
                kind: if text == "Stay" {
                    AnswerKind::No
                } else {
                    AnswerKind::Other
                },
                text,
            })
            .collect(),
        selected,
    }))
}

/// Names a question after what it says, wherever the marker is.
fn asked(question: Question) -> Question {
    let content = Question {
        selected: 0,
        ..question.clone()
    };
    Question {
        id: id_of(&content),
        ..question
    }
}

/// "Do you want to proceed?": a title under a rule, what the program is
/// about to do, the question and a numbered list of answers.
fn step(rows: &[String], cols: usize) -> Option<Question> {
    // The last list that starts with a 1.
    let first = rows
        .iter()
        .rposition(|row| NUMBERED.captures(row).is_some_and(|found| &found[3] == "1"))?;
    let mut choices: Vec<String> = Vec::new();
    let mut selected = None;
    let mut column = 0;
    let mut end = first;
    // A row under an answer that does not go on with its words describes it
    // ("Red" and under it "First choice."): put after a dot.
    let mut described = false;
    // A question the agent asks of its own accord has a bar in front of its
    // rows, and need not end with a question mark.
    let barred = rows[..first]
        .iter()
        .rev()
        .find(|row| !row.trim().is_empty())
        .is_some_and(|row| row.trim().starts_with('│'));
    while let Some(row) = rows.get(end) {
        let entry = NUMBERED.captures(row);
        let is_next = entry
            .as_ref()
            .is_some_and(|entry| entry[3].parse() == Ok(choices.len() + 1));
        match (entry, choices.last_mut()) {
            (Some(entry), _) if is_next => {
                if entry.get(2).is_some() && selected.replace(choices.len() as u32 + 1).is_some() {
                    return None;
                }
                column = length(row) - length(&entry[4]);
                described = false;
                choices.push(entry[4].to_owned());
            }
            // A long answer goes on in the next row, under its own words.
            (None, Some(last)) if !row.trim().is_empty() && indent(row) >= column => {
                if barred && !described && !wraps(&rows[end - 1], row, cols) {
                    described = true;
                    last.push_str(" · ");
                    last.push_str(row.trim());
                } else {
                    join(last, &rows[end - 1], row, cols);
                }
            }
            _ => break,
        }
        end += 1;
    }
    let mut selected = selected?;
    // Under the answers there is room for hints at keys and the frame, no more.
    if choices.len() < 2
        || rows[end..].iter().filter(|row| !row.trim().is_empty()).count() > 3
        // Boxes to tick and fields to type into need the terminal.
        || choices.iter().any(|text| text.starts_with(['[', '☐', '☑']))
    {
        return None;
    }

    // The question stands right above the answers.
    let mut above = &rows[..first];
    if above.last().is_some_and(|row| row.trim().is_empty()) {
        above = &above[..above.len() - 1];
    }
    let words = match barred {
        true => above
            .iter()
            .rev()
            .take(8)
            .take_while(|row| row.trim().starts_with('│'))
            .count(),
        false => above
            .iter()
            .rev()
            .take(3)
            .take_while(|row| {
                let text = row.trim();
                !(text.is_empty() || text.starts_with('│') || is_rule(text) || is_dashes(text))
            })
            .count(),
    };
    let (above, question) = above.split_at(above.len() - words);
    let text = question
        .iter()
        .map(|row| row.trim().trim_start_matches('│').trim())
        .filter(|row| !row.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if if barred {
        text.is_empty()
    } else {
        !text.ends_with('?')
    } {
        return None;
    }
    // Its last answer is a field to type into: that takes the terminal.
    if barred
        && choices
            .last()
            .is_some_and(|last| last.to_lowercase().starts_with("type something"))
    {
        choices.pop();
        if choices.len() < 2 || selected as usize > choices.len() {
            return None;
        }
    }
    selected = selected.min(choices.len() as u32);

    // What it is about: from the rule the program drew, down to the question.
    let (mut title, mut body) = ("", above);
    if let Some(rule) = above.iter().rposition(|row| is_rule(row.trim())) {
        body = &above[rule + 1..];
        while body.first().is_some_and(|row| row.trim().is_empty()) {
            body = &body[1..];
        }
        if let Some((first, rest)) = body.split_first() {
            (title, body) = (first.trim(), rest);
        }
    }
    let mut details: Vec<String> = Vec::new();
    let mut before = "";
    for row in body {
        let text = row.trim();
        // Rows of dashes part its sections; hints at keys mean nothing here.
        if text.is_empty() || is_dashes(text) || is_rule(text) {
            if details.last().is_some_and(|last| !last.is_empty()) {
                details.push(String::new());
            }
            before = "";
        } else if !KEY_HINT.is_match(text) {
            match details.last_mut() {
                // A row the program broke because the pane ended.
                Some(last) if !before.is_empty() && wraps(before, row, cols) => {
                    join(last, before, row, cols);
                }
                _ => details.push(row.clone()),
            }
            before = row;
        }
    }
    while details.last().is_some_and(String::is_empty) {
        details.pop();
    }
    let margin = details
        .iter()
        .filter(|row| !row.is_empty())
        .map(|row| indent(row))
        .min()
        .unwrap_or_default();
    Some(asked(Question {
        id: String::new(),
        about: About::Step,
        title: title.to_owned(),
        details: details
            .iter()
            .map(|row| row.chars().skip(margin).collect())
            .collect(),
        text,
        choices: choices
            .iter()
            .enumerate()
            .map(|(index, text)| {
                let text = KEY_AT_END.replace(text, "").into_owned();
                Answer {
                    id: index as u32 + 1,
                    kind: kind(&text),
                    text,
                }
            })
            .collect(),
        selected,
    }))
}

fn kind(text: &str) -> AnswerKind {
    let word = text
        .split([',', ' '])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    match word.as_str() {
        "yes" => AnswerKind::Yes,
        "no" => AnswerKind::No,
        _ => AnswerKind::Other,
    }
}

/// Puts a row at the end of the text that goes on in it.
fn join(text: &mut String, before: &str, row: &str, cols: usize) {
    if !splits_a_word(before, row.trim(), cols) {
        text.push(' ');
    }
    text.push_str(row.trim());
}

/// The next row's first word would not have fit at the end of this one.
fn wraps(row: &str, next: &str, cols: usize) -> bool {
    let word = next.split_whitespace().next().unwrap_or_default();
    length(row) + 1 + length(word) + 2 > cols
}

/// The row is full and what stands at its end goes on in the next one without
/// a space between: a word longer than the pane is wide (a path, a link).
fn splits_a_word(row: &str, next: &str, cols: usize) -> bool {
    if length(row) + 2 < cols {
        return false;
    }
    let end = row.chars().rev().take_while(|c| *c != ' ').count();
    let start = next.chars().take_while(|c| *c != ' ').count();
    end + start + 4 + indent(row) > cols
}

fn length(text: &str) -> usize {
    text.chars().count()
}

fn indent(row: &str) -> usize {
    row.chars().take_while(|c| *c == ' ').count()
}

fn is_rule(text: &str) -> bool {
    length(text) >= 10 && text.chars().all(|c| matches!(c, '─' | '━' | '▔'))
}

fn is_dashes(text: &str) -> bool {
    length(text) >= 6
        && text
            .chars()
            .all(|c| matches!(c, '╌' | '┄' | '┈' | '-' | ' '))
}

/// The panel the program draws under a line of `▔`.
fn panel(rows: &[String]) -> Option<&[String]> {
    let border = rows.iter().rposition(|row| row.contains('▔'))?;
    let mut panel = &rows[border + 1..];
    while panel.first().is_some_and(|row| row.trim().is_empty()) {
        panel = &panel[1..];
    }
    while panel.last().is_some_and(|row| row.trim().is_empty()) {
        panel = &panel[..panel.len() - 1];
    }
    (!panel.is_empty()).then_some(panel)
}

fn mark(text: &str) -> Option<(Mark, &str)> {
    let mut rest = text.chars();
    let mark = match rest.next()? {
        '✔' | '✓' => Mark::Ok,
        '✘' | '✗' | '×' => Mark::Failed,
        '⚠' => Mark::Warning,
        '◯' | '○' => Mark::Off,
        _ => return None,
    };
    Some((mark, rest.as_str().trim()))
}

/// A page of the menus the program opens for `/mcp`: the list of servers, a
/// server, its tools, one tool.
fn menu(rows: &[String], cols: usize) -> Option<Menu> {
    let (footer, content) = panel(rows)?.split_last()?;
    if !LEAVES.is_match(footer.trim()) {
        return None;
    }
    let (title, mut content) = content.split_first()?;
    let mut subtitle = "";
    if let Some((next, rest)) = content.split_first()
        && !next.trim().is_empty()
    {
        (subtitle, content) = (next.trim(), rest);
    }
    let (items, before) = items(content);
    let (fields, text) = values(before, cols);
    if items.list.is_empty() && fields.is_empty() && text.is_empty() {
        return None;
    }
    let title = title.trim();
    let names: Vec<&str> = items.list.iter().map(|item| item.name.as_str()).collect();
    let labels: Vec<&str> = fields.iter().map(|field| field.label.as_str()).collect();
    Some(Menu {
        id: id_of(&(title, names, labels)),
        root: matches!(title, "MCP servers" | "Manage MCP servers").then_some("connectors"),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        fields,
        items: items.list,
        selected: items.selected,
        text,
        more_above: items.above,
        more_below: items.below,
        can_select: footer.contains("enter to"),
    })
}

#[derive(Default)]
struct Items {
    list: Vec<Item>,
    selected: Option<usize>,
    above: u32,
    below: u32,
}

impl Items {
    fn add(&mut self, text: &str, status: Option<Mark>, group: &str, marked: bool) {
        let mut parts = GAP.splitn(text, 2);
        if marked {
            self.selected = Some(self.list.len());
        }
        self.list.push(Item {
            status,
            name: parts.next().unwrap_or_default().trim().to_owned(),
            detail: parts.next().unwrap_or_default().trim().to_owned(),
            group: group.to_owned(),
        });
    }

    /// "↓ 64 more"
    fn more(&mut self, text: &str) -> bool {
        let Some(found) = MORE.captures(text) else {
            return false;
        };
        let count = found[2].parse().unwrap_or_default();
        if &found[1] == "↑" {
            self.above = count;
        } else {
            self.below = count;
        }
        true
    }
}

/// The lines the program's marker moves through, and the rows above them.
fn items(content: &[String]) -> (Items, &[String]) {
    let mut items = Items::default();
    let Some(marker) = content.iter().position(|row| row.trim().starts_with("❯ ")) else {
        return (items, content);
    };
    let column = indent(&content[marker]) + 2;
    // The text of a row that starts in the items' column; the marked one counts.
    let entry = |row: &str| -> Option<(String, bool)> {
        let text = row.trim();
        match text.strip_prefix('❯') {
            Some(text) if indent(row) + 2 == column => Some((text.trim().to_owned(), true)),
            _ => (!text.is_empty() && indent(row) == column).then(|| (text.to_owned(), false)),
        }
    };
    let marked = entry(&content[marker]).unwrap_or_default().0;
    if mark(&marked).is_some() {
        // A list with headings: every row in the column is an item or a heading.
        let mut group = String::new();
        for row in content {
            let Some((text, marked)) = entry(row) else {
                continue;
            };
            if items.more(&text) {
                continue;
            }
            match mark(&text) {
                Some((status, name)) => items.add(name, Some(status), &group, marked),
                None => group = text,
            }
        }
        return (items, &[]);
    }
    // Choices in one block: the rows around the marked one.
    let start = content[..marker]
        .iter()
        .rposition(|row| entry(row).is_none())
        .map_or(0, |row| row + 1);
    for row in &content[start..] {
        let Some((text, marked)) = entry(row) else {
            break;
        };
        if !items.more(&text) {
            items.add(&text, None, "", marked);
        }
    }
    (items, &content[..start])
}

/// What stands above the choices of a page: named values, and plain text.
fn values(rows: &[String], cols: usize) -> (Vec<Field>, Vec<Block>) {
    struct Open {
        label: String,
        column: usize,
        value: String,
        /// The row was full: the value is cut inside a word.
        full: bool,
    }
    let mut fields: Vec<Field> = Vec::new();
    let mut blocks: Vec<Block> = Vec::new();
    let mut open: Option<Open> = None;
    let mut paragraph: Vec<&str> = Vec::new();

    fn close_field(open: &mut Option<Open>, fields: &mut Vec<Field>) {
        let Some(Open { label, value, .. }) = open.take() else {
            return;
        };
        let (status, value) = match mark(&value) {
            Some((status, value)) => (Some(status), value.to_owned()),
            None => (None, value),
        };
        fields.push(Field {
            label,
            value,
            status,
        });
    }
    fn close_paragraph(paragraph: &mut Vec<&str>, blocks: &mut Vec<Block>) {
        if paragraph.is_empty() {
            return;
        }
        let text = paragraph.join(" ");
        paragraph.clear();
        blocks.push(match text.strip_prefix('●') {
            Some(text) => Block::Bullet(text.trim().to_owned()),
            None => Block::Paragraph(text),
        });
    }

    for row in rows {
        let text = row.trim();
        let full = length(row) + 2 >= cols;
        if text.is_empty() {
            close_field(&mut open, &mut fields);
            close_paragraph(&mut paragraph, &mut blocks);
            continue;
        }
        if let Some(field) = open.as_mut().filter(|field| field.column == indent(row)) {
            if !field.full {
                field.value.push(' ');
            }
            field.value.push_str(text);
            field.full = full;
            continue;
        }
        close_field(&mut open, &mut fields);
        if let Some(found) = NAMED_VALUE.captures(row) {
            close_paragraph(&mut paragraph, &mut blocks);
            open = Some(Open {
                label: found[2].to_owned(),
                column: length(row) - length(&found[4]),
                value: found[4].to_owned(),
                full,
            });
            continue;
        }
        // A short line of its own above more text is a heading.
        if let [only] = paragraph[..]
            && only.split_whitespace().count() <= 2
            && only.ends_with(char::is_alphabetic)
            && !only.starts_with('●')
        {
            blocks.push(Block::Heading(only.to_owned()));
            paragraph.clear();
        }
        if text.starts_with('●') {
            close_paragraph(&mut paragraph, &mut blocks);
        }
        paragraph.push(text);
    }
    close_field(&mut open, &mut fields);
    close_paragraph(&mut paragraph, &mut blocks);
    (fields, blocks)
}

/// The program's own menu for going back in a conversation (`/rewind`).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Rewind {
    /// What was sent, the oldest first, with the marker at the end at first.
    List {
        /// The entry the marker is on, cut with "…" when it is long.
        selected: String,
        /// Everything on the page, to notice that the marker moved.
        picture: String,
    },
    /// The page after it: what to restore.
    Confirm {
        /// The number of the choice that leaves the files as they are.
        conversation: Option<u32>,
        message: String,
    },
}

/// The end of the list of [`Rewind`], which stands for no message.
pub(super) const CURRENT: &str = "(current)";

pub(super) fn rewind(rows: &[String]) -> Option<Rewind> {
    let panel: Vec<&str> = panel(rows)?.iter().map(|row| row.trim()).collect();
    if panel[0] != "Rewind" {
        return None;
    }
    let choices: Vec<(u32, String)> = panel
        .iter()
        .filter_map(|row| {
            let found = NUMBERED.captures(row)?;
            Some((found[3].parse().ok()?, found[4].to_owned()))
        })
        .collect();
    if !choices.is_empty() {
        let message: Vec<&str> = panel
            .iter()
            .filter_map(|row| Some(row.strip_prefix('│')?.trim()))
            .filter(|row| !AGO.is_match(row))
            .collect();
        return Some(Rewind::Confirm {
            conversation: choices
                .iter()
                .find(|(_, text)| text == "Restore conversation")
                .map(|(number, _)| *number),
            message: message.join(" "),
        });
    }
    panel.iter().find(|row| row.contains("enter to continue"))?;
    let marked = panel.iter().find_map(|row| row.strip_prefix('❯'))?;
    Some(Rewind::List {
        selected: marked.trim().to_owned(),
        picture: panel.join("\n"),
    })
}

/// Whether an entry of the list stands for a message: the list shows the
/// first line of a message, cut with "…" where the pane ends or the message
/// goes on.
pub(super) fn stands_for(entry: &str, message: &str) -> bool {
    let plain = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let whole = plain(message);
    let first = plain(
        message
            .lines()
            .find(|line| !line.is_empty())
            .unwrap_or_default(),
    );
    match entry.strip_suffix('…') {
        Some(start) => {
            let start = plain(start);
            !start.is_empty() && (whole.starts_with(&start) || first.starts_with(&start))
        }
        None => {
            let shown = plain(entry);
            !shown.is_empty() && (whole == shown || first == shown)
        }
    }
}

#[cfg(test)]
#[path = "read_tests.rs"]
mod tests;
