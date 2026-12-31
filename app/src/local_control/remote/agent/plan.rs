//! The plan an agent wrote for its person to look at, before it goes on.
//!
//! Each agent keeps such a plan in a place of its own, if it keeps one at all: its adapter says
//! where the plan of a session is (`claude::plan_file`), and what is there is read here, the same
//! way for every agent. The list of sessions says when a plan last changed (`plan`), so that a
//! client knows that there is one and when to read it again; `agent.plan` gives its text.

use std::io::Read as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use serde_json::{Value, json};

use super::millis;

/// Bytes of a plan's text that are given at most.
pub(super) const TEXT_MOST: usize = 200_000;

/// When the plan in `file` last changed, in milliseconds since 1970. `None` when there is no
/// such file. Asked for every session each time the sessions are listed: one look at the file's
/// record, and the file is not opened. A link is not a plan.
pub(super) fn changed(file: &Path) -> Option<u64> {
    let record = std::fs::symlink_metadata(file).ok()?;
    record
        .is_file()
        .then(|| record.modified().ok().map(millis))
        .flatten()
}

/// `agent.plan` for the plan in `file`: where it is, its text and when it last changed. Text
/// beyond [`TEXT_MOST`] is left out, which `cut` says. Nothing (`{}`) when there is no plan.
pub(super) fn read(file: Option<&Path>) -> Value {
    file.and_then(told).unwrap_or_else(|| json!({}))
}

fn told(path: &Path) -> Option<Value> {
    // The file itself, never what a link in its place leads to, and nothing that is waited for.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let record = file.metadata().ok()?;
    if !record.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(TEXT_MOST as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let (text, cut) = cut_text(&bytes);
    let mut said = json!({
        "path": path.to_string_lossy(),
        "text": text,
        "changed": record.modified().ok().map(millis).unwrap_or_default(),
    });
    if cut {
        said["cut"] = json!(true);
    }
    Some(said)
}

/// The first [`TEXT_MOST`] bytes of a text at most, up to the end of a whole character, and
/// whether something was left out.
fn cut_text(bytes: &[u8]) -> (String, bool) {
    if bytes.len() <= TEXT_MOST {
        return (String::from_utf8_lossy(bytes).into_owned(), false);
    }
    let mut end = TEXT_MOST;
    // The byte after the cut goes on a character that began before it.
    while end > 0 && bytes[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    (String::from_utf8_lossy(&bytes[..end]).into_owned(), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_is_given_with_where_it_is_and_when_it_changed() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("plan-for-review.md");
        assert_eq!(changed(&file), None);
        assert_eq!(read(Some(&file)), json!({}));
        assert_eq!(read(None), json!({}));
        std::fs::write(&file, "# The garden\n\n1. Plant the fern.\n").unwrap();
        let at = changed(&file).unwrap();
        assert!(at > 0);
        let said = read(Some(&file));
        assert_eq!(said["path"], &*file.to_string_lossy());
        assert_eq!(said["text"], "# The garden\n\n1. Plant the fern.\n");
        assert_eq!(said["changed"], at);
        assert!(said.get("cut").is_none());
    }

    #[test]
    fn a_long_plan_is_cut_at_a_whole_character() {
        let home = tempfile::tempdir().unwrap();
        let file = home.path().join("plan-for-review.md");
        // Two bytes each: the limit falls between two of them, or inside one.
        for lead in ["", "a"] {
            let text = format!("{lead}{}", "\u{e9}".repeat(TEXT_MOST));
            std::fs::write(&file, &text).unwrap();
            let said = read(Some(&file));
            let given = said["text"].as_str().unwrap();
            assert_eq!(said["cut"], true);
            assert!(given.len() <= TEXT_MOST && given.len() >= TEXT_MOST - 1);
            assert!(text.starts_with(given));
            assert!(!given.contains('\u{fffd}'));
        }
        // Exactly as long as may be: all of it.
        std::fs::write(&file, "a".repeat(TEXT_MOST)).unwrap();
        let said = read(Some(&file));
        assert_eq!(said["text"].as_str().unwrap().len(), TEXT_MOST);
        assert!(said.get("cut").is_none());
    }

    #[test]
    fn a_link_is_not_a_plan() {
        let home = tempfile::tempdir().unwrap();
        let kept = home.path().join("kept.md");
        std::fs::write(&kept, "not for a client").unwrap();
        let file = home.path().join("plan-for-review.md");
        std::os::unix::fs::symlink(&kept, &file).unwrap();
        assert_eq!(changed(&file), None);
        assert_eq!(read(Some(&file)), json!({}));
        // Nor is a folder of that name.
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_eq!(changed(&file), None);
        assert_eq!(read(Some(&file)), json!({}));
    }
}
