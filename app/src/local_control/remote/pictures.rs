//! `chat.picture`: a picture of an open conversation, one the agent looked at
//! (a step's result) or one the person sent. The items say how many there are
//! (`images`); the picture itself is read from the session's file when a client
//! shows it, small for the conversation and as it is to look at in full.

use std::fs::File;
use std::io::{BufRead as _, BufReader, Cursor, Seek as _, SeekFrom};
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _};
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use super::{OpError, OpResult, chat};

/// How many are read at once, for all clients.
const AT_ONCE: usize = 3;
static READING: Semaphore = Semaphore::const_new(AT_ONCE);

/// Pictures shown are mostly recent: the end of the file is searched first.
const END_BYTES: u64 = 64_000_000;
/// The largest that is passed on as it is.
const LARGEST: usize = 12_000_000;
/// The longest side a client may ask for.
const LONGEST_SIDE: u32 = 2_000;
/// How much of a picture's data is read first to know its size, in characters
/// of base64 (whole groups of four).
const SIZE_CHARS: usize = 64 * 1024;
/// A picture that is made smaller may not take more memory than this.
const MOST_MEMORY: u64 = 256 * 1024 * 1024;

/// `{"id": <the item's>, "index": 0, "side": 480}` next to the tab, as for
/// `chat.open`. Without `side` the picture comes as it is. The answer:
/// `{"type": "image/jpeg", "data": <base64>}`.
pub(super) async fn picture(source: chat::Source, args: Value) -> OpResult {
    let id = args["id"]
        .as_str()
        .filter(|id| valid(id))
        .ok_or_else(|| OpError::bad_request("id: the id of an item with images"))?
        .to_owned();
    let index = args["index"].as_u64().unwrap_or(0) as usize;
    let side = side(&args)?;
    let _turn = READING
        .acquire()
        .await
        .map_err(|_| OpError::new("unavailable", "the app is closing"))?;
    tokio::task::spawn_blocking(move || {
        let (kind, data) = source
            .lines_with(&id)
            .iter()
            .rev()
            .find_map(|line| in_record(line, &id, index))
            .ok_or_else(|| OpError::not_found("that picture is not in the session's file"))?;
        let bytes = STANDARD
            .decode(data.as_bytes())
            .map_err(|_| OpError::new("unavailable", "the picture cannot be read"))?;
        let (kind, bytes) = match side {
            Some(side) => ("image/jpeg".to_owned(), smaller(&bytes, side)?),
            None if bytes.len() <= LARGEST => (kind, bytes),
            None => ("image/jpeg".to_owned(), smaller(&bytes, LONGEST_SIDE)?),
        };
        Ok(json!({ "type": kind, "data": STANDARD.encode(bytes) }))
    })
    .await
    .map_err(|_| OpError::new("unavailable", "the picture cannot be read"))?
}

/// How large a client wants it at most, a side. `None`: as it is.
pub(super) fn side(args: &Value) -> Result<Option<u32>, OpError> {
    Ok(match &args["side"] {
        Value::Null => None,
        side => Some(
            side.as_u64()
                .filter(|side| (16..=u64::from(LONGEST_SIDE)).contains(side))
                .ok_or_else(|| {
                    OpError::bad_request(format!("side: between 16 and {LONGEST_SIDE}"))
                })? as u32,
        ),
    })
}

/// An item's id, as Claude Code gives them: it goes into a search, on another
/// machine into a script.
pub(super) fn valid(id: &str) -> bool {
    (8..=100).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The pictures in the blocks of a message.
pub(super) fn images(blocks: &Value) -> impl Iterator<Item = &Value> {
    blocks
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .filter(|block| block["type"] == "image")
}

/// How wide and how high each of them is shown, `null` where its data does not
/// say: a client keeps the right room for a picture it does not have yet.
pub(super) fn sizes(blocks: &Value) -> Vec<Value> {
    images(blocks)
        .map(|block| {
            block["source"]["data"]
                .as_str()
                .and_then(size)
                .map_or(Value::Null, |(width, height)| json!([width, height]))
        })
        .collect()
}

/// From the start of the data where that is enough, else from all of it (a
/// camera's file can have a preview and a color profile in front).
fn size(data: &str) -> Option<(u32, u32)> {
    let read = |data: &str| {
        let bytes = STANDARD.decode(data.as_bytes()).ok()?;
        let mut decoder = reader(&bytes)?.into_decoder().ok()?;
        let turned = decoder.orientation().is_ok_and(|turned| {
            matches!(
                turned,
                Orientation::Rotate90
                    | Orientation::Rotate270
                    | Orientation::Rotate90FlipH
                    | Orientation::Rotate270FlipH
            )
        });
        let (width, height) = decoder.dimensions();
        (width > 0 && height > 0).then_some(if turned {
            (height, width)
        } else {
            (width, height)
        })
    };
    data.get(..SIZE_CHARS).and_then(read).or_else(|| read(data))
}

fn reader(bytes: &[u8]) -> Option<image::ImageReader<Cursor<&[u8]>>> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MOST_MEMORY);
    reader.limits(limits);
    Some(reader)
}

/// The picture `index` of the item `id` in a record: its type, and its data
/// in base64.
fn in_record(line: &[u8], id: &str, index: usize) -> Option<(String, String)> {
    let entry: Value = serde_json::from_slice(line).ok()?;
    let blocks = match entry["type"].as_str()? {
        "attachment" if entry["uuid"] == id => &entry["attachment"]["prompt"],
        "user" if entry["uuid"] == id => &entry["message"]["content"],
        "user" => &entry["message"]["content"]
            .as_array()?
            .iter()
            .find(|block| block["type"] == "tool_result" && block["tool_use_id"] == id)?["content"],
        _ => return None,
    };
    let source = &images(blocks).nth(index)?["source"];
    let kind = source["media_type"].as_str()?;
    let data = source["data"].as_str().filter(|data| !data.is_empty())?;
    kind.starts_with("image/")
        .then(|| (kind.to_owned(), data.to_owned()))
}

/// The lines of the file at `path` that may hold a picture of the item `id`:
/// from its end, and only when there is none, from all of it.
pub(super) fn lines_with(path: &Path, id: &str) -> Vec<Vec<u8>> {
    records_with(path, id, "\"base64\"")
}

/// The lines of the file at `path` that name `id`, and have `also` in them.
pub(super) fn records_with(path: &Path, id: &str, also: &str) -> Vec<Vec<u8>> {
    let size = std::fs::metadata(path).map_or(0, |found| found.len());
    let from = size.saturating_sub(END_BYTES);
    let found = lines_from(path, id, also, from).unwrap_or_default();
    if !found.is_empty() || from == 0 {
        return found;
    }
    lines_from(path, id, also, 0).unwrap_or_default()
}

fn lines_from(path: &Path, id: &str, also: &str, from: u64) -> std::io::Result<Vec<Vec<u8>>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut lines = BufReader::with_capacity(1 << 20, file);
    let id = memchr::memmem::Finder::new(id);
    let also = memchr::memmem::Finder::new(also);
    let mut found = Vec::new();
    let mut line = Vec::new();
    while lines.read_until(b'\n', &mut line)? > 0 {
        // The ids stand near the ends of a line, the data between them; a
        // record of what was sent to the model repeats many pictures, and is
        // not the conversation.
        if also.find(&line).is_some()
            && id.find(&line).is_some()
            && !line.starts_with(b"{\"type\":\"api-request")
        {
            found.push(std::mem::take(&mut line));
        }
        line.clear();
    }
    Ok(found)
}

/// The picture as a JPEG whose longer side is `side` at most, upright: a JPEG
/// made here does not say how a camera was held.
pub(super) fn smaller(bytes: &[u8], side: u32) -> Result<Vec<u8>, OpError> {
    let unreadable = |_| OpError::new("unavailable", "the picture cannot be read");
    let mut decoder = reader(bytes)
        .ok_or_else(|| OpError::new("unavailable", "the picture cannot be read"))?
        .into_decoder()
        .map_err(unreadable)?;
    // `max_alloc` is about what a decoder needs besides the picture itself.
    if decoder.total_bytes() > MOST_MEMORY {
        return Err(OpError::new(
            "unavailable",
            "the picture is too large to be made smaller",
        ));
    }
    let held = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let picture = DynamicImage::from_decoder(decoder).map_err(unreadable)?;
    let mut picture = if picture.width().max(picture.height()) > side {
        picture.thumbnail(side, side)
    } else {
        picture
    };
    picture.apply_orientation(held);
    let mut jpeg = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 80)
        .encode_image(&picture.to_rgb8())
        .map_err(unreadable)?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> String {
        let mut bytes = Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(width, height)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        STANDARD.encode(bytes.into_inner())
    }

    fn block(data: &str) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}})
    }

    #[test]
    fn a_picture_is_found_in_its_record_only() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("s.jsonl");
        let (one, two) = (png(4, 4), png(8, 8));
        let lines = [
            json!({"type": "user", "uuid": "u-result-1", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "toolu_01ABC", "content": [
                    {"type": "text", "text": "a"}, block(&one), block(&two)]}]}}),
            json!({"type": "api-request-blob", "id": "toolu_01ABC", "x": [block("AAAA")]}),
            json!({"type": "assistant", "uuid": "a-0000001", "message": {"content": "toolu_01ABC \"base64\""}}),
            json!({"type": "user", "uuid": "u-message-1", "message": {"content": [block(&one), {"type": "text", "text": "look"}]}}),
            json!({"type": "attachment", "uuid": "q-message-1", "attachment": {"type": "queued_command", "prompt": [block(&two)]}}),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(&path, text).unwrap();
        let find = |id: &str, index| {
            lines_with(&path, id)
                .iter()
                .rev()
                .find_map(|line| in_record(line, id, index))
                .map(|(_, data)| data)
        };
        assert_eq!(find("toolu_01ABC", 0), Some(one.clone()));
        assert_eq!(find("toolu_01ABC", 1), Some(two.clone()));
        assert_eq!(find("toolu_01ABC", 2), None);
        assert_eq!(find("u-message-1", 0), Some(one));
        assert_eq!(find("q-message-1", 0), Some(two));
        assert_eq!(find("a-0000001", 0), None);
        assert_eq!(find("toolu_01XYZ", 0), None);
    }

    #[test]
    fn made_smaller_and_never_larger() {
        let size = |data: &str, side| {
            let jpeg = smaller(&STANDARD.decode(data).unwrap(), side).unwrap();
            let picture = image::load_from_memory(&jpeg).unwrap();
            (picture.width(), picture.height())
        };
        assert_eq!(size(&png(800, 1600), 480), (240, 480));
        assert_eq!(size(&png(100, 50), 480), (100, 50));
        assert!(smaller(b"not a picture", 480).is_err());
        // 35 bytes that say they are 65535 by 65535.
        let forged = b"GIF89a\xff\xff\xff\xff\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        assert!(smaller(forged, 480).is_err());
    }

    /// A camera's file: `more` bytes of other things in front, and how the camera was held.
    fn photo(width: u32, height: u32, held: u8, more: usize) -> String {
        let mut plain = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut plain)
            .encode_image(&DynamicImage::new_rgb8(width, height))
            .unwrap();
        let mut bytes = plain[..2].to_vec();
        let mut segment = |kind: u8, data: &[u8]| {
            bytes.extend([0xff, kind]);
            bytes.extend((data.len() as u16 + 2).to_be_bytes());
            bytes.extend(data);
        };
        let mut exif = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0".to_vec();
        exif.extend([held, 0, 0, 0, 0, 0, 0, 0]);
        segment(0xe1, &exif);
        for _ in 0..more / 60_000 {
            segment(0xe5, &[7; 60_000]);
        }
        bytes.extend(&plain[2..]);
        STANDARD.encode(bytes)
    }

    #[test]
    fn a_picture_says_how_large_it_is_shown() {
        let of = |blocks: &[Value]| sizes(&json!(blocks));
        assert_eq!(
            of(&[
                json!({"type": "text", "text": "a"}),
                block(&png(842, 900)),
                json!({"type": "image"}),
                block(&photo(400, 300, 1, 0)),
                block("not a picture"),
            ]),
            [
                json!([842, 900]),
                Value::Null,
                json!([400, 300]),
                Value::Null
            ]
        );
        // Held upright; and one with more in front of it than is read first.
        assert_eq!(of(&[block(&photo(400, 300, 6, 0))]), [json!([300, 400])]);
        assert_eq!(of(&[block(&photo(40, 30, 1, 240_000))]), [json!([40, 30])]);
        assert!(of(&[]).is_empty() && sizes(&json!("text")).is_empty());
        // The small copy stands the same way.
        let small = smaller(&STANDARD.decode(photo(400, 300, 6, 0)).unwrap(), 200).unwrap();
        let small = image::load_from_memory(&small).unwrap();
        assert_eq!((small.width(), small.height()), (150, 200));
    }

    #[test]
    fn ids_that_could_end_a_script_are_refused() {
        assert!(valid("toolu_01W2-x"));
        for id in [
            "",
            "short",
            "toolu_01'; id",
            "toolu_01\"abc",
            "../../../etc",
        ] {
            assert!(!valid(id), "{id}");
        }
    }
}
