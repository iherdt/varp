//! Fork: the vertical tabs panel cut into sections by date, status or folder,
//! as the phone app does it (`TabArrangement.swift`): the same headings, in the
//! same order, with the tab whose session did something last on top.

use std::collections::HashMap;

use chrono::{DateTime, Local, Utc};

use crate::workspace::session_places::SessionPlace;
use crate::workspace::tab_settings::VerticalTabsArrangement;

pub(super) const PINNED: &str = "Pinned";
const NO_SESSION: &str = "No session";
/// A session about which nothing more is known.
const SESSIONS: &str = "Sessions";
const NO_FOLDER: &str = "No folder";

/// What the arrangement goes by, for one tab.
pub(super) struct TabFacts {
    pub index: usize,
    pub pinned: bool,
    /// The session the tab shows.
    pub place: Option<SessionPlace>,
    /// For a tab that shows none: when the session it is named after last
    /// did something.
    pub seen: Option<DateTime<Utc>>,
    /// Where the session runs, else where the tab's shell is.
    pub folder: Option<String>,
}

/// One section of the list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Section {
    /// Tells it from the sections of every arrangement.
    pub id: String,
    /// None: tabs under no heading.
    pub title: Option<String>,
    /// Indexes into the window's tabs, in the order to show.
    pub tabs: Vec<usize>,
}

/// The tabs as sections. `Groups` is the window's own business and comes back
/// as one list, as `None` does.
pub(super) fn sections(
    mut tabs: Vec<TabFacts>,
    arrangement: VerticalTabsArrangement,
    now: DateTime<Local>,
) -> Vec<Section> {
    let name = match arrangement {
        VerticalTabsArrangement::Groups | VerticalTabsArrangement::None => {
            if tabs.is_empty() {
                return Vec::new();
            }
            return vec![Section {
                id: "all".to_owned(),
                title: None,
                tabs: tabs.iter().map(|tab| tab.index).collect(),
            }];
        }
        VerticalTabsArrangement::Date => "date",
        VerticalTabsArrangement::Status => "status",
        VerticalTabsArrangement::Folder => "folder",
    };

    // Pinned tabs stay on top, in tab order, however the rest is arranged.
    let pinned: Vec<usize> = tabs
        .iter()
        .filter(|tab| tab.pinned)
        .map(|tab| tab.index)
        .collect();
    tabs.retain(|tab| !tab.pinned);
    // The one that did something last comes first. The sort is stable, so tabs
    // about which nothing is known keep their order.
    let updated = |tab: &TabFacts| match &tab.place {
        Some(place) => place.updated,
        None => tab.seen,
    };
    tabs.sort_by_key(|tab| std::cmp::Reverse(updated(tab)));

    let mut found: HashMap<String, Vec<usize>> = HashMap::new();
    for tab in &tabs {
        let title = match arrangement {
            VerticalTabsArrangement::Date => date_title(tab, now).to_owned(),
            VerticalTabsArrangement::Status => match &tab.place {
                None => NO_SESSION.to_owned(),
                Some(place) => place.status_title().unwrap_or_else(|| SESSIONS.to_owned()),
            },
            _ => tab
                .folder
                .as_deref()
                .filter(|folder| !folder.is_empty())
                .map_or_else(|| NO_FOLDER.to_owned(), short_folder),
        };
        found.entry(title).or_default().push(tab.index);
    }

    let mut titles: Vec<String> = found.keys().cloned().collect();
    titles.sort_by_cached_key(|title| (rank(title, arrangement), title.to_lowercase()));

    let mut sections = Vec::with_capacity(titles.len() + 1);
    if !pinned.is_empty() {
        sections.push(Section {
            id: format!("{name}/pinned"),
            title: Some(PINNED.to_owned()),
            tabs: pinned,
        });
    }
    for title in titles {
        let tabs = found.remove(&title).unwrap_or_default();
        sections.push(Section {
            id: format!("{name}/section/{title}"),
            title: Some(title),
            tabs,
        });
    }
    sections
}

fn date_title(tab: &TabFacts, now: DateTime<Local>) -> &'static str {
    let Some(place) = &tab.place else {
        return NO_SESSION;
    };
    let Some(updated) = place.updated else {
        return SESSIONS;
    };
    let day = updated.with_timezone(&Local).date_naive();
    match (now.date_naive() - day).num_days() {
        ..=0 => "Today",
        1 => "Yesterday",
        2..=7 => "Previous 7 days",
        _ => "Older",
    }
}

/// Where a heading comes among the others; those of one rank go by name.
fn rank(title: &str, arrangement: VerticalTabsArrangement) -> u8 {
    match (arrangement, title) {
        (VerticalTabsArrangement::Folder, NO_FOLDER) => 1,
        (VerticalTabsArrangement::Folder, _) => 0,
        (_, "Today" | "Working") => 0,
        (_, "Yesterday") => 1,
        (_, "Previous 7 days") => 2,
        (_, "Older") => 3,
        (_, "Idle") => 5,
        (_, SESSIONS) => 6,
        (_, NO_SESSION) => 7,
        // Anything else Claude Code may say a session is doing.
        _ => 4,
    }
}

/// "/Users/me/Base" is "~/Base", on whichever machine the folder is.
fn short_folder(folder: &str) -> String {
    for homes in ["/Users/", "/home/"] {
        let Some(rest) = folder.strip_prefix(homes) else {
            continue;
        };
        return match rest.split_once('/') {
            Some((user, _)) if user.is_empty() => folder.to_owned(),
            Some((_, inside)) => format!("~/{inside}"),
            None if rest.is_empty() => folder.to_owned(),
            None => "~".to_owned(),
        };
    }
    folder.to_owned()
}

/// "4m", "19h", "3d": how long ago, as short as a list row needs it.
pub(super) fn age(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    match (now - since).num_seconds() {
        ..=59 => "now".to_owned(),
        seconds @ 60..=3599 => format!("{}m", seconds / 60),
        seconds @ 3600..=86399 => format!("{}h", seconds / 3600),
        seconds => format!("{}d", seconds / 86400),
    }
}

#[cfg(test)]
#[path = "tab_arrangement_tests.rs"]
mod tests;
