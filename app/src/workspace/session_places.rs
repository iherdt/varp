//! Fork: which agent session each pane shows, what it is doing and since when,
//! for the arrangements of the vertical tabs panel that go by it.
//!
//! The answer is the one the phone app gets (`local_control/remote/shown.rs`).
//! Finding it means looking at the running processes, and for a tab that is
//! connected to another machine asking that machine. So it is looked for only
//! while the panel is set to something that needs it, and off the app's own
//! thread.
//!
//! A tab that shows no session may carry the name of one that has ended, or
//! that runs where the tab does not show it. For such a tab the look also
//! says when that session last did something (`last_active`).

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use settings::Setting as _;
use warpui::r#async::Timer;
use warpui::windowing::WindowManager;
use warpui::{AppContext, Entity, EntityId, ModelContext, SingletonEntity};

use crate::pane_group::PaneId;
use crate::workspace::tab_settings::{
    TabSettings, TabSettingsChangedEvent, VerticalTabsArrangement,
};

/// How long after one look the next one starts.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// The same while none of the app's windows is in front.
const LOOK_EVERY_IN_BACKGROUND: Duration = Duration::from_secs(15);

/// What the vertical tabs panel lists, and how.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TabsView {
    pub arrangement: VerticalTabsArrangement,
    pub sessions_only: bool,
}

impl TabsView {
    pub fn current(app: &AppContext) -> Self {
        let settings = TabSettings::as_ref(app);
        Self {
            arrangement: *settings.vertical_tabs_arrangement.value(),
            sessions_only: *settings.vertical_tabs_sessions_only.value(),
        }
    }

    /// All tabs in the window's own groups: the panel as it is without the fork.
    pub fn is_default(&self) -> bool {
        !self.sessions_only && !self.is_rearranged()
    }

    /// Whether the list differs from the window's own groups.
    pub fn is_rearranged(&self) -> bool {
        self.arrangement != VerticalTabsArrangement::Groups
    }
}

/// The session a pane shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SessionPlace {
    /// The folder it runs in. Empty when not known.
    pub folder: String,
    /// What it is doing, in Claude Code's word (`busy`, `idle`). Empty when not known.
    pub status: String,
    /// When that last changed.
    pub updated: Option<DateTime<Utc>>,
}

impl SessionPlace {
    pub fn is_working(&self) -> bool {
        self.status == "busy"
    }

    /// The status as a heading: "Working", "Idle", or Claude Code's own word
    /// for anything else.
    pub fn status_title(&self) -> Option<String> {
        match self.status.as_str() {
            "" => None,
            "busy" => Some("Working".to_owned()),
            "idle" => Some("Idle".to_owned()),
            other => {
                let mut rest = other.chars();
                rest.next()
                    .map(|first| first.to_uppercase().collect::<String>() + rest.as_str())
            }
        }
    }
}

/// The sessions the panes of all windows show. Empty while nothing needs them.
pub struct SessionPlaces {
    /// By the pane's id as text.
    places: HashMap<String, SessionPlace>,
    /// By the tab's id as text, for a named tab none of whose panes shows a
    /// session: when the session of that name last did something.
    last_active: HashMap<String, DateTime<Utc>>,
    /// Whether a look has come back since they were last needed.
    known: bool,
    /// Whether a look, or the wait for the next one, is under way.
    looking: bool,
}

impl Entity for SessionPlaces {
    type Event = ();
}

impl SingletonEntity for SessionPlaces {}

impl SessionPlaces {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        ctx.subscribe_to_model(&TabSettings::handle(ctx), |me, _, event, ctx| {
            if matches!(
                event,
                TabSettingsChangedEvent::VerticalTabsArrangement { .. }
                    | TabSettingsChangedEvent::VerticalTabsSessionsOnly { .. }
                    | TabSettingsChangedEvent::UseVerticalTabs { .. }
            ) {
                me.look(ctx);
            }
        });
        let mut me = Self {
            places: HashMap::new(),
            last_active: HashMap::new(),
            known: false,
            looking: false,
        };
        me.look(ctx);
        me
    }

    pub fn is_known(app: &AppContext) -> bool {
        app.has_singleton_model::<Self>() && Self::as_ref(app).known
    }

    /// The session `pane_id` showed when it was last looked for.
    pub fn of(pane_id: PaneId, app: &AppContext) -> Option<&SessionPlace> {
        if !app.has_singleton_model::<Self>() {
            return None;
        }
        Self::as_ref(app).places.get(&pane_id.to_string())
    }

    /// When the session `tab` is named after last did something, for a tab
    /// that shows none. `tab` is the id of the tab's pane group.
    pub fn last_active(tab: EntityId, app: &AppContext) -> Option<DateTime<Utc>> {
        if !app.has_singleton_model::<Self>() {
            return None;
        }
        Self::as_ref(app).last_active.get(&tab.to_string()).copied()
    }

    fn look(&mut self, ctx: &mut ModelContext<Self>) {
        if self.looking {
            return;
        }
        if TabsView::current(ctx).is_default() || !*TabSettings::as_ref(ctx).use_vertical_tabs {
            if self.known {
                self.known = false;
                self.places.clear();
                self.last_active.clear();
                ctx.notify();
            }
            return;
        }
        #[cfg(all(feature = "local_fs", unix))]
        {
            use crate::local_control::shown;

            self.looking = true;
            let panes = shown::panes(ctx);
            let named = shown::named_tabs(ctx);
            let wanted = shown::Wanted {
                far: true,
                named: true,
            };
            ctx.spawn(
                async move { tokio::task::spawn_blocking(move || shown::look(panes, wanted)).await },
                move |me, found, ctx| {
                    if let Ok(found) = found {
                        me.last_active = last_active(&named, &found);
                        me.places = found
                            .places
                            .into_iter()
                            .map(|place| {
                                let updated = i64::try_from(place.updated)
                                    .ok()
                                    .filter(|millis| *millis > 0)
                                    .and_then(DateTime::from_timestamp_millis);
                                (
                                    place.pane,
                                    SessionPlace {
                                        folder: place.cwd,
                                        status: place.status,
                                        updated,
                                    },
                                )
                            })
                            .collect();
                    }
                    me.known = true;
                    // Also when nothing changed: how long ago something was goes on.
                    ctx.notify();
                    me.look_later(ctx);
                },
            );
        }
    }

    #[cfg(all(feature = "local_fs", unix))]
    fn look_later(&mut self, ctx: &mut ModelContext<Self>) {
        let wait = if WindowManager::as_ref(ctx).active_window().is_some() {
            LOOK_EVERY
        } else {
            LOOK_EVERY_IN_BACKGROUND
        };
        ctx.spawn(Timer::after(wait), |me, _, ctx| {
            me.looking = false;
            me.look(ctx);
        });
    }

    #[cfg(any(test, feature = "integration_tests"))]
    pub fn set_for_test(
        &mut self,
        places: impl IntoIterator<Item = (PaneId, SessionPlace)>,
        ctx: &mut ModelContext<Self>,
    ) {
        self.places = places
            .into_iter()
            .map(|(pane_id, place)| (pane_id.to_string(), place))
            .collect();
        self.known = true;
        self.looking = true;
        ctx.notify();
    }

    #[cfg(test)]
    pub fn new_for_test() -> Self {
        Self {
            places: HashMap::new(),
            last_active: HashMap::new(),
            known: false,
            // Never looks by itself.
            looking: true,
        }
    }
}

/// For every named tab that shows no session: when the session of its name
/// last did something, where that is known.
#[cfg(all(feature = "local_fs", unix))]
fn last_active(
    named: &[(String, String)],
    found: &crate::local_control::shown::Found,
) -> HashMap<String, DateTime<Utc>> {
    let showing: HashSet<&str> = found.places.iter().map(|place| place.tab()).collect();
    named
        .iter()
        .filter(|(tab, _)| !showing.contains(tab.as_str()))
        .filter_map(|(tab, name)| {
            let at = i64::try_from(*found.named.get(name)?).ok()?;
            Some((tab.clone(), DateTime::from_timestamp_millis(at)?))
        })
        .collect()
}
