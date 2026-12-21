//! Files a remote client hands over, for example a photo for a message to an
//! agent. They are stored in `~/.varp/uploads`, the only place this writes,
//! and the answer is the path of the new file. Files there are removed after
//! 14 days.
//!
//! A file may be meant for a pane (`tab`, and `pane`, on the last piece). When
//! that pane shows another machine over ssh or mosh and no session of this
//! Mac, the file is passed on to that machine and the answer is its path
//! there; see `far`.
//!
//! A request is one line of at most 1 MiB, so a file arrives in pieces:
//! `file.put {"upload": "<any id>", "name": "photo.jpg", "data": "<base64>", "done": false}`
//! as often as needed, the last one with `"done": true`.

use std::collections::HashMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use serde_json::{Value, json};

use super::ops::PaneRef;
use super::{BridgeSpawner, OpError, OpResult, chat, far, sessions};

/// One file at most.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Files a client may have in flight at once.
const MAX_OPEN_UPLOADS: usize = 4;

const KEEP: Duration = Duration::from_secs(14 * 24 * 60 * 60);

pub(super) struct Upload {
    path: PathBuf,
    file: File,
    bytes: u64,
}

/// Files that were begun and not finished when the connection ended.
pub(super) fn discard(uploads: &mut HashMap<String, Upload>) {
    for (_, upload) in uploads.drain() {
        let _ = std::fs::remove_file(upload.path);
    }
}

pub(super) fn put(args: &Value, uploads: &mut HashMap<String, Upload>) -> OpResult {
    let id = args
        .get("upload")
        .and_then(Value::as_str)
        .filter(|id| (1..=64).contains(&id.len()))
        .ok_or_else(|| {
            OpError::bad_request("upload is required: any id, the same for every piece of one file")
        })?;
    let data = args
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| OpError::bad_request("data is required (base64)"))?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|err| OpError::bad_request(format!("data is not base64: {err}")))?;
    let done = args.get("done").and_then(Value::as_bool).unwrap_or(false);

    if !uploads.contains_key(id) {
        if uploads.len() >= MAX_OPEN_UPLOADS {
            return Err(OpError::new("busy", "too many files at once"));
        }
        let name = args.get("name").and_then(Value::as_str).unwrap_or_default();
        uploads.insert(id.to_owned(), begin(name)?);
    }
    let upload = uploads.get_mut(id).expect("inserted above");
    let result = if upload.bytes + bytes.len() as u64 > MAX_FILE_BYTES {
        Err(OpError::new(
            "too_large",
            "the file is too large (64 MB at most)",
        ))
    } else {
        upload
            .file
            .write_all(&bytes)
            .map_err(|err| OpError::new("unavailable", format!("could not store the file: {err}")))
    };
    if let Err(error) = result {
        if let Some(upload) = uploads.remove(id) {
            let _ = std::fs::remove_file(upload.path);
        }
        return Err(error);
    }
    upload.bytes += bytes.len() as u64;
    if !done {
        return Ok(json!({ "bytes": upload.bytes }));
    }
    let upload = uploads.remove(id).expect("present above");
    Ok(json!({ "bytes": upload.bytes, "path": upload.path.to_string_lossy() }))
}

/// For the answer to the last piece of a file that names a pane: passes the
/// file on when the pane shows another machine, and answers its path there.
pub(super) async fn pass_on(answer: Value, args: &Value, spawner: &BridgeSpawner) -> OpResult {
    let Some(path) = answer
        .get("path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
    else {
        return Ok(answer);
    };
    if args.get("tab").is_none() {
        return Ok(answer);
    }
    let pane = PaneRef::from_args(args)?;
    // A pane that is gone or is no terminal: the file stays here.
    let Ok(chat::Seen {
        shell: Some(shell),
        rows,
        ..
    }) = chat::seen(&pane, spawner).await
    else {
        return Ok(answer);
    };
    tokio::task::spawn_blocking(move || {
        let processes = sessions::processes();
        let here = dirs::home_dir().and_then(|home| {
            sessions::resolve(
                Some(shell),
                &rows,
                &sessions::records(&home, &processes),
                &processes,
                sessions::tmux_location,
            )
        });
        if here.is_some() {
            return Ok(answer);
        }
        let Some(route) = far::route(shell, &processes, far::args_of) else {
            return Ok(answer);
        };
        // The file here is removed only once it is there: when passing it on fails, it
        // stays (and goes with the old uploads).
        match far::put(&route, &path) {
            Some(there) => {
                let _ = std::fs::remove_file(&path);
                Ok(json!({ "bytes": answer["bytes"], "path": there, "far": true }))
            }
            None => Err(OpError::new(
                "unavailable",
                "the file could not be passed on to the machine this pane is connected to",
            )),
        }
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the file could not be passed on"))?
}

fn begin(name: &str) -> Result<Upload, OpError> {
    let unavailable =
        |what: &str, err: std::io::Error| OpError::new("unavailable", format!("{what}: {err}"));
    let dir = dirs::home_dir()
        .ok_or_else(|| OpError::new("unavailable", "no home folder"))?
        .join(".varp")
        .join("uploads");
    std::fs::create_dir_all(&dir).map_err(|err| unavailable("no place to store the file", err))?;
    std::fs::set_permissions(&dir, Permissions::from_mode(0o700))
        .map_err(|err| unavailable("could not protect the folder", err))?;
    remove_old(&dir);
    if kept_bytes(&dir) > MAX_KEPT_BYTES {
        return Err(OpError::new(
            "unavailable",
            "the files sent to this computer take 1 GB already; they are removed after a while",
        ));
    }

    let mut name: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(80)
        .collect();
    if name.is_empty() || name.starts_with('.') {
        name.insert_str(0, "file");
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    for attempt in 0..50 {
        let file_name = match attempt {
            0 => format!("{stamp}-{name}"),
            n => format!("{stamp}-{n}-{name}"),
        };
        let path = dir.join(file_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => {
                return Ok(Upload {
                    path,
                    file,
                    bytes: 0,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(unavailable("could not store the file", err)),
        }
    }
    Err(OpError::new(
        "unavailable",
        "could not find a free file name",
    ))
}

/// What the files sent to this Mac and still kept take, at most: more are refused.
const MAX_KEPT_BYTES: u64 = 1024 * 1024 * 1024;

fn kept_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.metadata().ok())
                .filter(|meta| meta.is_file())
                .map(|meta| meta.len())
                .sum()
        })
        .unwrap_or(0)
}

fn remove_old(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age > KEEP);
        if meta.is_file() && old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
