//! Fork: which agent session each pane shows, what it is doing and since when,
//! for the arrangements of the vertical tabs panel that go by it.
//!
//! The answer is the one the phone app gets (`local_control/remote/shown.rs`).
//! Finding it means looking at the running processes, and for a tab that is
//! connected to another machine asking that machine. So it is looked for only
//! as far as the panel needs it ([`Looks`]), and off the app's own thread.
//!
//! A tab that shows no session may carry the name of one that has ended, or
//! that runs where the tab does not show it. For such a tab the look also
//! says when that session last did something (`last_active`).
//!
//! The same look says what a row marks of a session in every arrangement: how
//! many agents of its own it has at work, and whether it leads them
//! (`local_control/remote/agent/leads.rs`). Nothing more is read for that: the
//! count is the one the phone gets, worked out at most every few seconds for a
//! session, and who leads is held in memory. It also says the session's name
//! and what its agent calls it, by which a tab has its star (`favorites`).

use std::collections::HashMap;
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
    /// Its name. Empty when it has none.
    pub name: String,
    /// What its agent calls it, as the list of sessions tells it (`session`): a tab is found
    /// by it for its star (`favorites`).
    pub session: String,
    /// The folder it runs in. Empty when not known.
    pub folder: String,
    /// What it is doing, in Claude Code's word (`busy`, `idle`). Empty when not known.
    pub status: String,
    /// When that last changed.
    pub updated: Option<DateTime<Utc>>,
    /// How many agents of its own it has at work right now: those it handed a
    /// part of its work to. 0 when none works, and when that is not known.
    pub helpers: u32,
    /// Whether it leads: it was told to hand its work to agents of its own,
    /// and that was not ended. `None` where the computer remembers no such
    /// thing of the conversation: a session of another machine, or one whose
    /// agent gives it no id.
    pub lead: Option<bool>,
}

/// The badge a row has for the agents a session has of its own: whether the session leads
/// them, and how many are at work. A session that neither leads nor has an agent at work has
/// none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentsBadge {
    /// The session leads, with this many agents at work. The badge is there at 0 too: a
    /// lead is always marked.
    Lead(u32),
    /// The session does not lead and has this many agents at work: never 0.
    AtWork(u32),
}

impl AgentsBadge {
    pub fn leads(self) -> bool {
        matches!(self, AgentsBadge::Lead(_))
    }

    /// The number it shows: how many agents are at work. `None` at none, as for a lead none
    /// of whose agents works: its glyph stands alone.
    pub fn number(self) -> Option<u32> {
        let (AgentsBadge::Lead(at_work) | AgentsBadge::AtWork(at_work)) = self;
        (at_work > 0).then_some(at_work)
    }

    /// What it says while the pointer rests on it.
    pub fn words(self) -> String {
        let at_work = self.number().map(|at_work| match at_work {
            1 => "1 thread at work".to_owned(),
            more => format!("{more} threads at work"),
        });
        match (self.leads(), at_work) {
            (true, Some(at_work)) => format!("Project · {at_work}"),
            (true, None) => "Project".to_owned(),
            (false, at_work) => at_work.unwrap_or_default(),
        }
    }
}

impl SessionPlace {
    pub fn is_working(&self) -> bool {
        self.status == "busy"
    }

    pub fn leads(&self) -> bool {
        self.lead == Some(true)
    }

    /// The badge of its row for the agents it has of its own. `None` when it does not lead
    /// and none works: then the row has no badge.
    pub fn agents_badge(&self) -> Option<AgentsBadge> {
        match (self.leads(), self.helpers) {
            (true, at_work) => Some(AgentsBadge::Lead(at_work)),
            (false, 0) => None,
            (false, at_work) => Some(AgentsBadge::AtWork(at_work)),
        }
    }

    /// The entry for it in the menu of its tab: the words, and whether
    /// choosing it makes the session lead (or ends that). `None` where
    /// nothing is remembered of the conversation.
    pub fn lead_entry(&self) -> Option<(&'static str, bool)> {
        Some(match self.lead? {
            true => ("Remove from Projects", false),
            false => ("Make It a Project", true),
        })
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

/// What the person is told when a session could not be told to lead
/// (`lead`), or to lead no longer: `why` is the computer's own short reason
/// ("the agent is not at its prompt"). A note, not an error: nothing is
/// broken, and the same entry does it a moment later.
pub fn lead_refusal(lead: bool, why: &str) -> String {
    let why = why.trim().trim_end_matches('.');
    match (lead, why.is_empty()) {
        (true, true) => "Not made a project just now.".to_owned(),
        (true, false) => format!("Not made a project: {why}."),
        (false, true) => "It is still a project.".to_owned(),
        (false, false) => format!("It is still a project: {why}."),
    }
}

/// How far a look goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Looks {
    /// Nothing is looked for: the tabs are not listed in the panel.
    Not,
    /// The panel lists the tabs as the window has them. Only what a row marks
    /// is looked for (agents at work, a lead), among the sessions of this
    /// computer, and only while a program runs in some terminal.
    Marks,
    /// The panel lists sessions or goes by them: all of it, the sessions of
    /// other machines and the sessions tabs are named after included.
    All,
}

impl Looks {
    fn of(view: TabsView, uses_vertical_tabs: bool) -> Self {
        match (uses_vertical_tabs, view.is_default()) {
            (false, _) => Looks::Not,
            (true, true) => Looks::Marks,
            (true, false) => Looks::All,
        }
    }
}

/// What the rows mark of the sessions: for each pane that has something to
/// mark, how many agents work and whether the session leads. In the order of
/// the panes' ids.
#[cfg(any(test, all(feature = "local_fs", unix)))]
fn marks(places: &HashMap<String, SessionPlace>) -> Vec<(&str, u32, bool)> {
    let mut marks: Vec<_> = places
        .iter()
        .filter(|(_, place)| place.helpers > 0 || place.leads())
        .map(|(pane, place)| (pane.as_str(), place.helpers, place.leads()))
        .collect();
    marks.sort_unstable();
    marks
}

/// Which session each pane shows: a tab has its star by it (`favorites`). In the order of
/// the panes' ids.
#[cfg(any(test, all(feature = "local_fs", unix)))]
fn shows(places: &HashMap<String, SessionPlace>) -> Vec<(&str, &str, &str)> {
    let mut shows: Vec<_> = places
        .iter()
        .map(|(pane, place)| (pane.as_str(), place.name.as_str(), place.session.as_str()))
        .collect();
    shows.sort_unstable();
    shows
}

/// The sessions the panes of all windows show. Empty while nothing needs them.
pub struct SessionPlaces {
    /// By the pane's id as text.
    places: HashMap<String, SessionPlace>,
    /// By the tab's id as text, for a named tab none of whose panes shows a
    /// session: when the session of that name last did something.
    last_active: HashMap<String, DateTime<Utc>>,
    /// Whether a look at everything ([`Looks::All`]) has come back since
    /// that was last needed.
    known: bool,
    /// Whether a look, or the wait for the next one, is under way.
    looking: bool,
    /// Which look that is. One begun anew ([`Self::look_now`]) has the next
    /// number: what comes back for an earlier one is dropped.
    round: u64,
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
                // At once: what is needed has changed.
                me.look_now(ctx);
            }
        });
        let mut me = Self {
            places: HashMap::new(),
            last_active: HashMap::new(),
            known: false,
            looking: false,
            round: 0,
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

    /// Looks now, whatever is under way: something was done that the rows
    /// show (a session was told to lead), or what is needed has changed.
    pub fn look_now(&mut self, ctx: &mut ModelContext<Self>) {
        // A test says itself what is known (`set_for_test`).
        if cfg!(test) {
            return;
        }
        self.round += 1;
        self.looking = false;
        self.look(ctx);
    }

    fn look(&mut self, ctx: &mut ModelContext<Self>) {
        if self.looking {
            return;
        }
        let looks = Looks::of(
            TabsView::current(ctx),
            *TabSettings::as_ref(ctx).use_vertical_tabs,
        );
        if looks != Looks::All && self.known {
            self.known = false;
            self.last_active.clear();
            ctx.notify();
        }
        if looks == Looks::Not {
            if !self.places.is_empty() {
                self.places.clear();
                ctx.notify();
            }
            return;
        }
        #[cfg(all(feature = "local_fs", unix))]
        {
            use crate::local_control::shown;

            self.looking = true;
            let round = self.round;
            let panes = shown::panes(ctx);
            // No program runs in any terminal: no session is shown, and
            // nothing is looked at.
            if looks == Looks::Marks && panes.runs_nothing() {
                self.took(HashMap::new(), looks, ctx);
                self.look_later(ctx);
                return;
            }
            let all = looks == Looks::All;
            let named = match all {
                true => shown::named_tabs(ctx),
                false => Vec::new(),
            };
            let wanted = shown::Wanted {
                far: all,
                named: all,
            };
            ctx.spawn(
                async move { tokio::task::spawn_blocking(move || shown::look(panes, wanted)).await },
                move |me, found, ctx| {
                    if me.round != round {
                        return;
                    }
                    match found {
                        Ok(Some(found)) => {
                            me.last_active = last_active(&named, &found);
                            let places = found.places.into_iter().map(kept).collect();
                            me.took(places, looks, ctx);
                        }
                        // It could not be told what runs: what was known stands.
                        _ if all => {
                            me.known = true;
                            ctx.notify();
                        }
                        _ => {}
                    }
                    me.look_later(ctx);
                },
            );
        }
    }

    /// Keeps what a look found, and has the panel drawn again where it shows
    /// something else for it.
    #[cfg(all(feature = "local_fs", unix))]
    fn took(
        &mut self,
        places: HashMap<String, SessionPlace>,
        looks: Looks,
        ctx: &mut ModelContext<Self>,
    ) {
        // A panel that lists the tabs as they are shows the marks and nothing
        // else of a session. While something is starred, a tab also has its
        // star by the session it shows.
        let stars = !crate::workspace::favorites::FavoriteTabs::list(ctx).is_empty();
        let same = looks == Looks::Marks
            && marks(&self.places) == marks(&places)
            && (!stars || shows(&self.places) == shows(&places));
        self.places = places;
        self.known = looks == Looks::All;
        // Otherwise also when nothing changed: how long ago something was goes on.
        if !same {
            ctx.notify();
        }
    }

    #[cfg(all(feature = "local_fs", unix))]
    fn look_later(&mut self, ctx: &mut ModelContext<Self>) {
        let wait = if WindowManager::as_ref(ctx).active_window().is_some() {
            LOOK_EVERY
        } else {
            LOOK_EVERY_IN_BACKGROUND
        };
        let round = self.round;
        ctx.spawn(Timer::after(wait), move |me, _, ctx| {
            if me.round != round {
                return;
            }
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
            round: 0,
        }
    }
}

/// A session as a look found it, in what the panel shows of it: the pane's id
/// as text, and the session.
#[cfg(all(feature = "local_fs", unix))]
fn kept(place: crate::local_control::shown::Place) -> (String, SessionPlace) {
    let updated = i64::try_from(place.updated)
        .ok()
        .filter(|millis| *millis > 0)
        .and_then(DateTime::from_timestamp_millis);
    let lead = place.leads();
    (
        place.pane,
        SessionPlace {
            name: place.name,
            session: place.session,
            folder: place.cwd,
            status: place.status,
            updated,
            helpers: place.helpers.unwrap_or(0),
            lead,
        },
    )
}

/// For every named tab that shows no session: when the session of its name
/// last did something, where that is known.
#[cfg(all(feature = "local_fs", unix))]
fn last_active(
    named: &[(String, String)],
    found: &crate::local_control::shown::Found,
) -> HashMap<String, DateTime<Utc>> {
    crate::local_control::shown::resting(named, found)
        .into_iter()
        .filter_map(|(tab, at)| {
            let at = i64::try_from(at).ok()?;
            Some((tab, DateTime::from_timestamp_millis(at)?))
        })
        .collect()
}

#[cfg(test)]
#[path = "session_places_tests.rs"]
mod tests;
