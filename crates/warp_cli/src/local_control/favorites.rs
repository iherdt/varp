//! `varpctrl favorites`: the tabs that are starred (this fork; see PATCHES.md).
//!
//! Varp keeps the favorites of its computer, and the phones and its own tab list show them. A
//! favorite is a name: the tab of that name has the star. Without more, the command lists
//! them in the person's order; `add NAME` stars a name and `remove NAME` takes the star away.
//!
//! It goes through the socket Varp keeps for its phones, with the operations a phone uses:
//! `favorites`, `favorites.add` and `favorites.remove`.

use clap::{Args, Subcommand};
use local_control::protocol::ControlError;
use serde_json::{Value, json};

use super::agents::Varp;
use super::output::{write_json, write_json_line};
use crate::agent::OutputFormat;

/// The favorites: all of them, or a change of one.
#[derive(Debug, Clone, Args)]
pub struct FavoritesArgs {
    #[command(subcommand)]
    pub command: Option<FavoriteCommand>,
}

/// Changes of the favorites.
#[derive(Debug, Clone, Subcommand)]
pub enum FavoriteCommand {
    /// Star a name: the tab that goes by it is a favorite, here and on the phones.
    Add {
        /// The name of the tab, or of the session it shows.
        name: String,
    },

    /// Take the star of a name away.
    Remove {
        /// The name, as `favorites` lists it.
        name: String,
    },
}

/// One of the operations for the favorites. A Varp from before them says so in plain words.
fn ask(op: &str, args: Value) -> Result<Value, ControlError> {
    Varp::connect()?.call(op, args).map_err(|refused| {
        match refused.details.as_deref() == Some("unknown_op") {
            true => ControlError::with_details(
                refused.code,
                "this Varp keeps no favorites: it is a version from before `varpctrl favorites`",
                "unknown_op",
            ),
            false => refused,
        }
    })
}

/// A line for each favorite, in the person's order.
fn list_lines(said: &Value) -> Vec<String> {
    let favorites = said["favorites"].as_array().cloned().unwrap_or_default();
    favorites
        .iter()
        .filter_map(|favorite| favorite["name"].as_str())
        .map(str::to_owned)
        .collect()
}

/// What came of `add` for `name`, in a sentence. `said`: Varp's answer.
fn added_words(name: &str, said: &Value) -> String {
    match said["changed"] == false {
        true => format!("{name} is a favorite already."),
        false => format!("{name} is a favorite now."),
    }
}

/// What came of `remove` for `name`, in a sentence.
fn removed_words(name: &str, said: &Value) -> String {
    match said["changed"] == false {
        true => format!("{name} is not a favorite."),
        false => format!("{name} is no longer a favorite."),
    }
}

pub(super) fn run_favorites_command(
    args: FavoritesArgs,
    output_format: OutputFormat,
) -> Result<(), ControlError> {
    let pretty = matches!(output_format, OutputFormat::Pretty | OutputFormat::Text);
    let write = |value: &Value| match output_format {
        OutputFormat::Ndjson => write_json_line(value),
        _ => write_json(value),
    };
    match args.command {
        None => {
            let said = ask("favorites", json!({}))?;
            if !pretty {
                return write(&said);
            }
            let lines = list_lines(&said);
            if lines.is_empty() {
                println!("No tab is a favorite.");
            }
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
        Some(FavoriteCommand::Add { name }) => {
            let said = ask("favorites.add", json!({ "name": name }))?;
            if !pretty {
                return write(&said);
            }
            println!("{}", added_words(&name, &said));
            Ok(())
        }
        Some(FavoriteCommand::Remove { name }) => {
            let said = ask("favorites.remove", json!({ "name": name }))?;
            if !pretty {
                return write(&said);
            }
            println!("{}", removed_words(&name, &said));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::super::{ControlArgs, ControlCommand};
    use super::*;

    fn said(changed: bool) -> Value {
        json!({ "version": 4, "changed": changed, "favorites": [
            { "name": "FERN", "session": "s-fern" },
            { "name": "PINE" },
        ]})
    }

    #[test]
    fn the_favorites_one_in_each_line_in_their_order() {
        assert_eq!(list_lines(&said(false)), ["FERN", "PINE"]);
        assert!(list_lines(&json!({ "version": 0, "favorites": [] })).is_empty());
    }

    #[test]
    fn what_came_of_a_change_in_a_sentence() {
        assert_eq!(added_words("FERN", &said(true)), "FERN is a favorite now.");
        assert_eq!(
            added_words("FERN", &said(false)),
            "FERN is a favorite already."
        );
        assert_eq!(
            removed_words("ASH", &said(true)),
            "ASH is no longer a favorite."
        );
        assert_eq!(removed_words("ASH", &said(false)), "ASH is not a favorite.");
    }

    #[test]
    fn the_words_of_the_command() {
        let command = |words: &[&str]| {
            let args = ControlArgs::try_parse_from(words).expect("it parses");
            match args.command {
                ControlCommand::Favorites(args) => args.command,
                other => panic!("not the favorites: {other:?}"),
            }
        };
        assert!(command(&["varpctrl", "favorites"]).is_none());
        let added = command(&["varpctrl", "favorites", "add", "FERN"]);
        assert!(matches!(added, Some(FavoriteCommand::Add { name }) if name == "FERN"));
        let removed = command(&["varpctrl", "favorites", "remove", "MAPLE ASH"]);
        assert!(matches!(removed, Some(FavoriteCommand::Remove { name }) if name == "MAPLE ASH"));
        // A name is needed, and nothing else is taken.
        assert!(ControlArgs::try_parse_from(["varpctrl", "favorites", "add"]).is_err());
        assert!(ControlArgs::try_parse_from(["varpctrl", "favorites", "star", "FERN"]).is_err());
    }
}
