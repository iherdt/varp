//! The favorites, for a client: the tabs a person has starred (`workspace::favorites`).
//!
//! A phone showed its own stars only. The computer keeps them now, so that every phone and
//! the computer's own tab list show the same ones, and a star set on one appears on the
//! others at once.
//!
//! ```text
//! favorites          {}                                   the list and its version
//! favorites.add      {"name", "session"?, "at"?}          adds one
//! favorites.remove   {"name"}                             takes one away
//! favorites.move     {"name", "to"}                       puts one at another place
//! favorites.rename   {"name", "to"}                       one goes by another name
//! favorites.merge    {"favorites": [{"name", "session"?}]} takes over a list a client kept
//! ```
//!
//! Each answers with the list as it is then, `{"version": N, "favorites": [...]}`, and one
//! that changes something also with `changed`. All of them can be repeated: adding one that
//! is there, removing or moving or renaming one that is not, and handing over the same list
//! again change nothing.
//!
//! Whenever the list changes, whoever changed it, every connected client is sent
//! `{"event": "favorites", "data": {"version": N, "favorites": [...]}}`. A client that
//! connects is sent nothing by itself: it asks with `favorites`.

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::ops::required_str;
use super::{OpError, OpResult};
use crate::workspace::favorites::{self, Favorite, Favorites, LONGEST, MOST, Store};

/// Whether `op` is one of these.
pub(super) fn is_op(op: &str) -> bool {
    matches!(
        op,
        "favorites"
            | "favorites.add"
            | "favorites.remove"
            | "favorites.move"
            | "favorites.rename"
            | "favorites.merge"
    )
}

/// One of the operations, on the favorites of this computer. A change writes a file: not on
/// the thread that serves the client.
pub(super) async fn op(op: &str, args: &Value) -> OpResult {
    let (op, args) = (op.to_owned(), args.clone());
    tokio::task::spawn_blocking(move || op_on(&favorites::store(), &op, &args))
        .await
        .map_err(|_| OpError::new("internal", "the favorites could not be changed"))?
}

/// The event with the list, as every client is sent it after a change.
fn event(now: &Favorites) -> String {
    json!({ "event": "favorites", "data": now }).to_string()
}

/// Sends a client the list whenever it changes, from when `changed` began to follow
/// (`Store::follow`). Of several changes in a row a client that is slow gets the last one:
/// each event is the whole list.
pub(super) async fn tell(
    mut changed: watch::Receiver<Arc<Favorites>>,
    out_tx: mpsc::Sender<String>,
) {
    while changed.changed().await.is_ok() {
        let now = changed.borrow_and_update().clone();
        if out_tx.send(event(&now)).await.is_err() {
            return;
        }
    }
}

/// A place in the list, counted from 0.
fn place(args: &Value, key: &str) -> Result<Option<usize>, OpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(at) => at
            .as_u64()
            .map(|at| Some(usize::try_from(at).unwrap_or(usize::MAX)))
            .ok_or_else(|| OpError::bad_request(format!("{key} must be a place, counted from 0"))),
    }
}

/// A favorite as a client says it: `name`, and `session` when it knows one.
fn favorite(said: &Value) -> Result<Favorite, OpError> {
    let name = required_str(said, "name")?;
    let session = match said.get("session") {
        None | Some(Value::Null) => None,
        Some(Value::String(session)) => Some(session.as_str()),
        Some(_) => return Err(OpError::bad_request("session must be text")),
    };
    Favorite::new(name, session).ok_or_else(|| {
        OpError::bad_request(format!(
            "name must not be empty, and name and session have at most {LONGEST} characters"
        ))
    })
}

/// A name a favorite gets.
fn new_name(args: &Value, key: &str) -> Result<String, OpError> {
    let name = required_str(args, key)?;
    Favorite::new(name, None)
        .map(|favorite| favorite.name)
        .ok_or_else(|| {
            OpError::bad_request(format!(
                "{key} must not be empty and has at most {LONGEST} characters"
            ))
        })
}

fn answer(now: &Favorites, before: &Favorites) -> Value {
    let mut answer = json!(now);
    answer["changed"] = json!(now.version != before.version);
    answer
}

fn op_on(store: &Store, op: &str, args: &Value) -> OpResult {
    let before = store.said();
    match op {
        "favorites" => Ok(json!(*before)),
        "favorites.add" => {
            let favorite = favorite(args)?;
            let at = place(args, "at")?;
            let (added, now) = store.change(|kept| kept.add(favorite, at));
            added
                .map_err(|_| OpError::new("full", format!("there are {MOST} favorites already")))?;
            Ok(answer(&now, &before))
        }
        "favorites.remove" => {
            let name = required_str(args, "name")?;
            let ((), now) = store.change(|kept| kept.remove(name));
            Ok(answer(&now, &before))
        }
        "favorites.move" => {
            let name = required_str(args, "name")?;
            let to = place(args, "to")?.ok_or_else(|| OpError::bad_request("to is required"))?;
            let ((), now) = store.change(|kept| kept.move_to(name, to));
            Ok(answer(&now, &before))
        }
        "favorites.rename" => {
            let name = required_str(args, "name")?;
            let to = new_name(args, "to")?;
            let ((), now) = store.change(|kept| kept.rename(name, &to));
            Ok(answer(&now, &before))
        }
        "favorites.merge" => {
            let said = args
                .get("favorites")
                .and_then(Value::as_array)
                .ok_or_else(|| OpError::bad_request("favorites is required: a list"))?;
            // One that cannot be kept (no name, too long) is left out, the others are taken.
            let handed_over: Vec<Favorite> =
                said.iter().filter_map(|said| favorite(said).ok()).collect();
            let unfit = said.len() - handed_over.len();
            let (merged, now) = store.change(|kept| kept.merge(handed_over));
            let mut answer = answer(&now, &before);
            answer["added"] = json!(merged.added);
            if merged.left_out + unfit > 0 {
                answer["left_out"] = json!(merged.left_out + unfit);
            }
            Ok(answer)
        }
        other => Err(OpError::new(
            "unknown_op",
            format!("unknown operation {other:?}"),
        )),
    }
}

#[cfg(test)]
#[path = "favorites_tests.rs"]
mod tests;
