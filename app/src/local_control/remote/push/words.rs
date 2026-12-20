//! The words of a notification: the question an agent asks, or the start of
//! what it said last.

use std::path::PathBuf;

use super::super::transcript::{self, Lines};

/// A notification's text is at most this long, in characters.
pub(super) const LONGEST: usize = 600;

/// Where the words of a session are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// A Claude Code session of this Mac, by its id.
    Claude(String),
    /// A file of items, as an agent that reports itself writes it.
    Items(PathBuf),
    /// A Claude Code conversation in a file: the copy of a session of another machine.
    ClaudeFile(PathBuf),
    Unknown,
}

impl Source {
    fn latest(&self) -> Option<transcript::Latest> {
        match self {
            Self::Claude(session) => {
                let home = dirs::home_dir()?;
                let file = transcript::session_file(&home, session)?;
                Some(transcript::latest(&file, Lines::Claude))
            }
            Self::Items(file) => Some(transcript::latest(file, Lines::Items)),
            Self::ClaudeFile(file) => Some(transcript::latest(file, Lines::Claude)),
            Self::Unknown => None,
        }
    }

    /// What the agent asks: the step it waits with, else what it said last.
    pub(super) fn question(&self) -> Option<String> {
        let latest = self.latest()?;
        latest.step.or(latest.said).and_then(|text| plain(&text))
    }

    /// What the agent said when it finished.
    pub(super) fn answer(&self) -> Option<String> {
        self.latest()?.said.and_then(|text| plain(&text))
    }
}

/// Text as a notification shows it: without the marks of Markdown that would
/// stand there as signs, without empty lines, and not longer than
/// [`LONGEST`].
pub(super) fn plain(text: &str) -> Option<String> {
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches('#')
                .replace("**", "")
                .replace('`', "")
                .trim()
                .to_owned()
        })
        .filter(|line| !line.is_empty() && line.chars().any(char::is_alphanumeric))
        .collect();
    let text = lines.join("\n");
    if text.is_empty() {
        return None;
    }
    Some(match text.char_indices().nth(LONGEST - 1) {
        Some((end, _)) => format!("{}\u{2026}", text[..end].trim_end()),
        None => text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_made_plain_and_short() {
        assert_eq!(
            plain("## Done\n\n**Both** drafts are in `out/`.\n\n---\n\n- one\n").as_deref(),
            Some("Done\nBoth drafts are in out/.\n- one")
        );
        assert_eq!(plain(" \n\n"), None);
        assert_eq!(plain("```\n---\n```"), None);
        let long = plain(&"ä".repeat(2000)).expect("text");
        assert_eq!(long.chars().count(), LONGEST);
        assert!(long.ends_with('\u{2026}'));
    }

    #[test]
    fn the_words_come_from_the_end_of_the_conversation() {
        let folder = tempfile::tempdir().expect("a folder");
        let file = folder.path().join("chat");
        std::fs::write(
            &file,
            concat!(
                r#"{"t":"user","id":"1","text":"Send it"}"#,
                "\n",
                r#"{"t":"text","id":"2","text":"I will **check** first."}"#,
                "\n",
                r#"{"t":"tool","id":"3","name":"Read","label":"Read draft.md"}"#,
                "\n",
                r#"{"t":"done","id":"3","error":false}"#,
                "\n",
                r#"{"t":"tool","id":"4","name":"Ask","label":"Which of the two drafts?"}"#,
                "\n",
            ),
        )
        .expect("written");
        let source = Source::Items(file.clone());
        assert_eq!(
            source.question().as_deref(),
            Some("Which of the two drafts?")
        );
        assert_eq!(source.answer().as_deref(), Some("I will check first."));
        // The person's next message starts a new turn: nothing is the latest.
        let mut more = std::fs::read_to_string(&file).expect("read");
        more.push_str("{\"t\":\"done\",\"id\":\"4\",\"error\":false}\n{\"t\":\"user\",\"id\":\"5\",\"text\":\"The first\"}\n");
        std::fs::write(&file, more).expect("written");
        assert_eq!(source.question(), None);
        assert_eq!(source.answer(), None);
        assert_eq!(Source::Unknown.answer(), None);
        assert_eq!(Source::Items(folder.path().join("none")).answer(), None);
    }
}
