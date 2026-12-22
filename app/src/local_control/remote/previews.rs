//! `chat.file`: a file that was sent with a message, for a client that shows it
//! in the conversation: a small picture of it, made by the Mac's own previews
//! (Quick Look knows nearly every kind of file), or the file itself, to open it.
//!
//! Only for files in the folders where sent files are put: Varp's own
//! (`~/.varp/uploads`), and Claude Code's for files from its other apps
//! (`~/.claude/uploads`).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{OpError, OpResult, chat, pictures};

/// Part of macOS. Elsewhere a client shows the file's name.
const QUICK_LOOK: &str = "/usr/bin/qlmanage";
const QUICK_LOOK_TIMEOUT: Duration = Duration::from_secs(12);

/// How many are made at once, for all clients.
static MAKING: Semaphore = Semaphore::const_new(2);

/// The largest file that is passed on as it is.
const LARGEST: u64 = 25_000_000;
/// The largest picture that is read to be made smaller.
const LARGEST_PICTURE: u64 = 60_000_000;

const FOLDERS: [&str; 2] = [".varp/uploads", ".claude/uploads"];

/// `{"path": <as the message has it>, "side": 640}` next to the tab, as for
/// `chat.open`. The answer: `{"type": "image/jpeg", "bytes": <the file's size>,
/// "data": <base64>}`; without `side` the file itself.
pub(super) async fn file(source: chat::Source, args: Value) -> OpResult {
    let asked = args["path"]
        .as_str()
        .filter(|path| !path.is_empty() && path.len() <= 2_000)
        .ok_or_else(|| OpError::bad_request("path: of a file that was sent"))?
        .to_owned();
    let side = pictures::side(&args)?;
    if !source.is_here() {
        return Err(OpError::new(
            "unavailable",
            "the file is on another computer",
        ));
    }
    let _turn = MAKING
        .acquire()
        .await
        .map_err(|_| OpError::new("unavailable", "the app is closing"))?;
    tokio::task::spawn_blocking(move || {
        let path = dirs::home_dir()
            .and_then(|home| sent(&home, &asked))
            .ok_or_else(|| {
                OpError::not_found("there is no such file among those that were sent")
            })?;
        let bytes = std::fs::metadata(&path).map_or(0, |file| file.len());
        let unreadable = || OpError::new("unavailable", "the file cannot be read");
        let (kind, data) = match side {
            Some(side) => ("image/jpeg", small(&path, bytes, side)?),
            None if bytes <= LARGEST => (
                "application/octet-stream",
                std::fs::read(&path).map_err(|_| unreadable())?,
            ),
            None => {
                return Err(OpError::new(
                    "unavailable",
                    "the file is too large to open here",
                ));
            }
        };
        Ok(json!({ "type": kind, "bytes": bytes, "data": STANDARD.encode(data) }))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the file cannot be read"))?
}

/// The file at a path in a message, when it is one of those that were sent.
fn sent(home: &Path, asked: &str) -> Option<PathBuf> {
    let path = match asked.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(asked),
    };
    let path = path.canonicalize().ok().filter(|path| path.is_file())?;
    FOLDERS
        .iter()
        .filter_map(|folder| home.join(folder).canonicalize().ok())
        .any(|folder| path.starts_with(folder))
        .then_some(path)
}

fn small(path: &Path, bytes: u64, side: u32) -> Result<Vec<u8>, OpError> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp")
        && bytes <= LARGEST_PICTURE
    {
        if let Ok(picture) = std::fs::read(path) {
            return pictures::smaller(&picture, side);
        }
    }
    let picture = quick_look(path, side)
        .ok_or_else(|| OpError::new("unavailable", "there is no preview of this kind of file"))?;
    pictures::smaller(&picture, side)
}

/// The first page, or what stands for the file, as a PNG.
fn quick_look(path: &Path, side: u32) -> Option<Vec<u8>> {
    let folder = tempfile::tempdir().ok()?;
    let mut child = Command::new(QUICK_LOOK)
        .args(["-t", "-s", &side.to_string(), "-o"])
        .arg(folder.path())
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let until = Instant::now() + QUICK_LOOK_TIMEOUT;
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > until {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let made = std::fs::read_dir(folder.path())
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|made| made.extension().is_some_and(|extension| extension == "png"))?;
    std::fs::read(made).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_files_that_were_sent() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        let uploads = home.join(".varp/uploads");
        let claude = home.join(".claude/uploads/a-session");
        std::fs::create_dir_all(&uploads).unwrap();
        std::fs::create_dir_all(&claude).unwrap();
        std::fs::write(home.join("private.txt"), "x").unwrap();
        std::fs::write(uploads.join("20261222-012129-Gmail.pdf"), "x").unwrap();
        std::fs::write(claude.join("ea8abc88-With space.pdf"), "x").unwrap();
        std::os::unix::fs::symlink(home.join("private.txt"), uploads.join("link.txt")).unwrap();
        let full = |path: &str| home.join(path).to_str().unwrap().to_owned();
        let known = ".varp/uploads/20261222-012129-Gmail.pdf";
        assert_eq!(sent(&home, &full(known)), Some(home.join(known)));
        assert_eq!(sent(&home, &format!("~/{known}")), Some(home.join(known)));
        let other = ".claude/uploads/a-session/ea8abc88-With space.pdf";
        assert_eq!(sent(&home, &full(other)), Some(home.join(other)));
        for path in [
            full("private.txt"),
            full(".varp/uploads/../../private.txt"),
            full(".varp/uploads/link.txt"),
            full(".varp/uploads"),
            full(".varp/uploads/none.pdf"),
            "private.txt".to_owned(),
        ] {
            assert_eq!(sent(&home, &path), None, "{path}");
        }
    }

    /// A page that says how large it is, as the smallest PDF there is.
    #[test]
    #[cfg(target_os = "macos")]
    fn a_document_has_a_picture() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("page.pdf");
        std::fs::write(
            &path,
            "%PDF-1.1\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
             3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 300 600]>>endobj\ntrailer<</Root 1 0 R>>\n",
        )
        .unwrap();
        // Quick Look needs a person who is signed in on this computer.
        let Some(made) = quick_look(&path, 400) else {
            eprintln!("no Quick Look here");
            return;
        };
        let made = image::load_from_memory(&made).unwrap();
        assert!(
            made.height() > made.width(),
            "{} by {}",
            made.width(),
            made.height()
        );
        assert!(small(&path, 10, 200).is_ok());
    }
}
