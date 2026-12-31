//! Fork: the favorites, the tabs a person has starred.
//!
//! The person stars tabs on a phone or here, and every device shows the same stars: so the
//! computer keeps them, and the phones read and change them through the remote bridge
//! (`local_control/remote/favorites.rs`).
//!
//! A favorite is the name a tab was starred as, and the session the tab showed then. The
//! name is the tab's own when it has one, else the name of the session it shows, else its
//! title. The session is kept so that the tab is found again after it got another name. A
//! favorite matches a tab that shows its session, or that goes by its name. Several tabs may
//! match one favorite (two tabs of the same name): all of them carry the star. The computer's
//! ids for its tabs are no part of it: they are new whenever the app starts.
//!
//! The list is in the person's order, unique by name, at most [`MOST`] long, and has a
//! version that goes up by one with every change. It is in `~/.varp/favorites.json`, for the
//! owner only, written whole under another name and then renamed. It is read once and kept in
//! memory. A file that is missing or cannot be read means that nothing is starred.
//!
//! [`FavoriteTabs`] holds the list for the rows of the tab list and the menu of a tab, on the
//! app's own thread: nothing is read and nothing is locked while a row is drawn.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use warpui::{AppContext, Entity, ModelContext, SingletonEntity};

use crate::pane_group::{PaneGroup, PaneId};
use crate::workspace::session_places::SessionPlaces;

/// Favorites that are kept at most.
pub const MOST: usize = 500;

/// The longest name, and the longest session, in characters.
pub const LONGEST: usize = 500;

const FILE: &str = "favorites.json";

/// What the star of a tab says while the pointer rests on it.
pub const FAVORITE_TOOLTIP: &str = "Favorite";

/// A starred tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Favorite {
    /// What the tab was starred as.
    pub name: String,
    /// The session the tab showed then, as the list of sessions tells it (`session`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

impl Favorite {
    /// `None` for a name that is empty or too long, and for a session that is too long. The
    /// name is kept as it is, since a tab is found by it; an empty session is none.
    pub fn new(name: &str, session: Option<&str>) -> Option<Self> {
        let session = session.filter(|session| !session.is_empty());
        let fits = |text: &str| text.chars().count() <= LONGEST;
        let good = !name.trim().is_empty() && fits(name) && session.is_none_or(fits);
        good.then(|| Self {
            name: name.to_owned(),
            session: session.map(str::to_owned),
        })
    }

    /// Whether it is the star of a tab that goes by `name` and shows `session`.
    pub fn matches(&self, name: &str, session: Option<&str>) -> bool {
        let shows_it = match (self.session.as_deref(), session) {
            (Some(mine), Some(shown)) => mine == shown,
            _ => false,
        };
        shows_it || self.name == name
    }
}

/// As many as are kept already ([`MOST`]): one more is refused.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// What came of a list that was handed over ([`Favorites::merge`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Merged {
    pub added: usize,
    /// Those for which there was no room.
    pub left_out: usize,
}

/// The favorites in the person's order, and how often they have changed. This is also how the
/// file, an answer to a client and an event say them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Favorites {
    #[serde(default)]
    pub version: u64,
    #[serde(default)]
    pub favorites: Vec<Favorite>,
}

impl Favorites {
    /// What a file says. Anything in it that could not have been put there is left out.
    fn read(bytes: &[u8]) -> Self {
        let read: Self = serde_json::from_slice(bytes).unwrap_or_default();
        let mut kept = Self {
            version: read.version,
            favorites: Vec::new(),
        };
        for favorite in read.favorites {
            let Some(favorite) = Favorite::new(&favorite.name, favorite.session.as_deref()) else {
                continue;
            };
            if kept.at(&favorite.name).is_none() && kept.favorites.len() < MOST {
                kept.favorites.push(favorite);
            }
        }
        kept
    }

    fn at(&self, name: &str) -> Option<usize> {
        self.favorites
            .iter()
            .position(|favorite| favorite.name == name)
    }

    /// The first favorite that matches a tab which goes by `name` and shows `session`.
    pub fn of(&self, name: &str, session: Option<&str>) -> Option<&Favorite> {
        self.favorites
            .iter()
            .find(|favorite| favorite.matches(name, session))
    }

    /// Adds one: at the place `at` (0 is the first; past the end is the end), else at the
    /// end. One of that name is there already: nothing changes.
    pub fn add(&mut self, favorite: Favorite, at: Option<usize>) -> Result<(), Full> {
        if self.at(&favorite.name).is_some() {
            return Ok(());
        }
        if self.favorites.len() >= MOST {
            return Err(Full);
        }
        let at = at.unwrap_or(usize::MAX).min(self.favorites.len());
        self.favorites.insert(at, favorite);
        Ok(())
    }

    /// Takes the one of that name away. There is none: nothing changes.
    pub fn remove(&mut self, name: &str) {
        self.favorites.retain(|favorite| favorite.name != name);
    }

    /// Takes the star of a tab away: every favorite that matches it.
    pub fn remove_of(&mut self, name: &str, session: Option<&str>) {
        self.favorites
            .retain(|favorite| !favorite.matches(name, session));
    }

    /// Puts the one of that name at the place `to` of the list as it is afterwards (0 is the
    /// first; past the end is the end). There is none: nothing changes.
    pub fn move_to(&mut self, name: &str, to: usize) {
        let Some(from) = self.at(name) else {
            return;
        };
        let moved = self.favorites.remove(from);
        let to = to.min(self.favorites.len());
        self.favorites.insert(to, moved);
    }

    /// The one named `name` goes by `to` from now on, in its place. One that has that name
    /// already becomes one with it: it goes, and gives its session where the renamed one has
    /// none. There is none named `name`: nothing changes.
    pub fn rename(&mut self, name: &str, to: &str) {
        if name == to || self.at(name).is_none() {
            return;
        }
        let other = self.at(to).map(|other| self.favorites.remove(other));
        let Some(at) = self.at(name) else {
            return;
        };
        let renamed = &mut self.favorites[at];
        renamed.name = to.to_owned();
        if renamed.session.is_none() {
            renamed.session = other.and_then(|other| other.session);
        }
    }

    /// Takes over a list a client kept by itself: those that are not here yet are added at
    /// the end, in the order they come in. One is here already when one of its name is, or
    /// one with its session (the same tab, starred under an earlier name). Nothing is taken
    /// away and nothing that is here changes its place, so a second time changes nothing.
    pub fn merge(&mut self, handed_over: impl IntoIterator<Item = Favorite>) -> Merged {
        let mut merged = Merged::default();
        for favorite in handed_over {
            let here = self.favorites.iter().any(|kept| {
                kept.name == favorite.name
                    || (kept.session.is_some() && kept.session == favorite.session)
            });
            if here {
                continue;
            }
            if self.favorites.len() >= MOST {
                merged.left_out += 1;
                continue;
            }
            self.favorites.push(favorite);
            merged.added += 1;
        }
        merged
    }
}

/// The favorites of this computer and the file they are kept in (none: they are kept in
/// memory only).
pub struct Store {
    file: Option<PathBuf>,
    /// One change at a time: the file is written in the order of the changes.
    changing: Mutex<()>,
    /// What is kept now. Whoever follows it hears of every change.
    said: watch::Sender<Arc<Favorites>>,
}

impl Store {
    /// Reads the file, once.
    pub fn open(file: Option<PathBuf>) -> Self {
        let kept = file
            .as_deref()
            .and_then(|file| std::fs::read(file).ok())
            .map(|bytes| Favorites::read(&bytes))
            .unwrap_or_default();
        Self {
            file,
            changing: Mutex::new(()),
            said: watch::Sender::new(Arc::new(kept)),
        }
    }

    /// The list as it is now. Nothing is read for it.
    pub fn said(&self) -> Arc<Favorites> {
        self.said.borrow().clone()
    }

    /// Hears of every change from now on: the list as it is after it.
    pub fn follow(&self) -> watch::Receiver<Arc<Favorites>> {
        self.said.subscribe()
    }

    /// Whether a change is written to a file: then it is not for the app's own thread.
    pub fn writes(&self) -> bool {
        self.file.is_some()
    }

    /// Makes a change, and answers with what came of it and the list as it is afterwards.
    /// When the list is another one then, its version goes up by one, it is written and
    /// everybody who follows hears of it. Otherwise nothing happens at all.
    pub fn change<R>(&self, change: impl FnOnce(&mut Favorites) -> R) -> (R, Arc<Favorites>) {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let before = self.said();
        let mut now = Favorites::clone(&before);
        let done = change(&mut now);
        if now.favorites == before.favorites {
            return (done, before);
        }
        now.version = before.version + 1;
        if let Some(file) = &self.file {
            let written = serde_json::to_vec(&now)
                .map_err(std::io::Error::other)
                .and_then(|bytes| write(file, &bytes));
            // Kept in memory all the same: the stars are right for as long as the app runs.
            if let Err(error) = written {
                log::warn!("the favorites could not be written: {error}");
            }
        }
        let now = Arc::new(now);
        self.said.send_replace(now.clone());
        (done, now)
    }
}

/// Writes the file whole: under another name first, then renamed, for the owner only.
#[cfg(unix)]
fn write(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};

    if let Some(folder) = file.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let half = file.with_extension("json.new");
    let _ = std::fs::remove_file(&half);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&half)?;
    out.write_all(bytes)?;
    // Not `sync_all`, which on macOS has the disk empty its own cache and takes long: after a
    // crash of the app or of the system the file is whole all the same.
    // SAFETY: the file is open for as long as the call takes.
    if unsafe { libc::fsync(out.as_raw_fd()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::fs::rename(half, file)
}

#[cfg(not(unix))]
fn write(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(folder) = file.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let half = file.with_extension("json.new");
    std::fs::write(&half, bytes)?;
    std::fs::rename(half, file)
}

fn file() -> Option<PathBuf> {
    // Tests keep nothing in the home folder: each has a store of its own.
    if cfg!(test) {
        return None;
    }
    Some(dirs::home_dir()?.join(".varp").join(FILE))
}

static STORE: LazyLock<Arc<Store>> = LazyLock::new(|| Arc::new(Store::open(file())));

/// The favorites of this computer, read when they are first asked for.
pub fn store() -> Arc<Store> {
    STORE.clone()
}

/// The pane of a tab whose session is the tab's: the one a message would go to.
pub fn tab_pane(pane_group: &PaneGroup, app: &AppContext) -> Option<PaneId> {
    let visible = pane_group.visible_pane_ids();
    let focused = pane_group.focused_pane_id(app);
    match visible.contains(&focused) {
        true => Some(focused),
        false => visible.first().copied(),
    }
}

/// What a tab is starred as: its own name, else the name of the session it shows, else its
/// title.
pub fn name_of(
    given: Option<&str>,
    session: Option<&str>,
    title: impl FnOnce() -> String,
) -> String {
    let named = |name: &&str| !name.is_empty();
    match given.filter(named).or(session.filter(named)) {
        Some(name) => name.to_owned(),
        None => title(),
    }
}

/// A tab's title as a client is told it.
fn title_of(pane_group: &PaneGroup, app: &AppContext) -> String {
    #[cfg(unix)]
    {
        crate::local_control::remote::state::tab_title(pane_group, app)
    }
    #[cfg(not(unix))]
    {
        pane_group.display_title(app)
    }
}

/// What the favorites go by for a tab: its name, and the session it shows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shown {
    pub name: String,
    pub session: Option<String>,
    /// The name is the tab's own: not the one of the session it shows, and not its title.
    own_name: bool,
    /// The name is the tab's title: it has no name of its own and shows no session.
    titled: bool,
    /// Its pane, when a program runs there and no look has said yet which session that is
    /// (the look of `SessionPlaces` does not go to other machines in every arrangement).
    unknown: Option<PaneId>,
}

impl Shown {
    /// From what is held in memory: nothing is looked for.
    pub fn of(pane_group: &PaneGroup, app: &AppContext) -> Self {
        let pane = tab_pane(pane_group, app);
        let runs = pane
            .and_then(|pane| pane_group.terminal_view_from_pane_id(pane, app))
            .is_some_and(|terminal| terminal.as_ref(app).is_long_running());
        let place = pane
            .filter(|_| runs)
            .and_then(|pane| SessionPlaces::of(pane, app));
        let given = pane_group.given_name(app);
        let own_name = given.as_deref().is_some_and(|name| !name.is_empty());
        let of_session = place.is_some_and(|place| !place.name.is_empty());
        let name = name_of(
            given.as_deref(),
            place.map(|place| place.name.as_str()),
            || title_of(pane_group, app),
        );
        Self {
            name,
            session: place
                .map(|place| place.session.clone())
                .filter(|session| !session.is_empty()),
            own_name,
            titled: !own_name && !of_session,
            unknown: pane.filter(|_| runs && place.is_none()),
        }
    }

    /// What a tab that was renamed is starred as from now on: its own name, else the name of
    /// the session it shows. `None` without either: then its favorite keeps the name it has.
    pub fn renamed(pane_group: &PaneGroup, app: &AppContext) -> Option<String> {
        let shown = Self::of(pane_group, app);
        (!shown.titled).then_some(shown.name)
    }
}

/// The favorites as the tab list and the menu of a tab see them.
pub struct FavoriteTabs {
    store: Arc<Store>,
    kept: Arc<Favorites>,
}

impl Entity for FavoriteTabs {
    type Event = ();
}

impl SingletonEntity for FavoriteTabs {}

impl FavoriteTabs {
    pub fn new(ctx: &mut ModelContext<Self>) -> Self {
        let store = store();
        let me = Self {
            kept: store.said(),
            store,
        };
        me.follow(me.store.follow(), ctx);
        me
    }

    /// With a list of its own, kept in memory only.
    #[cfg(test)]
    pub fn new_for_test() -> Self {
        let store = Arc::new(Store::open(None));
        Self {
            kept: store.said(),
            store,
        }
    }

    /// Takes every change of the list, whoever made it: a phone, the command line, this app.
    fn follow(&self, mut changed: watch::Receiver<Arc<Favorites>>, ctx: &mut ModelContext<Self>) {
        ctx.spawn(
            async move {
                let heard = changed.changed().await.is_ok();
                let now = heard.then(|| changed.borrow_and_update().clone());
                (now, changed)
            },
            |me, (now, changed), ctx| {
                let Some(now) = now else {
                    return;
                };
                me.took(now, ctx);
                me.follow(changed, ctx);
            },
        );
    }

    fn took(&mut self, now: Arc<Favorites>, ctx: &mut ModelContext<Self>) {
        if now.version > self.kept.version {
            self.kept = now;
            ctx.notify();
        }
    }

    fn kept(app: &AppContext) -> Option<&Favorites> {
        app.has_singleton_model::<Self>()
            .then(|| Self::as_ref(app).kept.as_ref())
    }

    /// The favorites, in the person's order.
    pub fn list(app: &AppContext) -> &[Favorite] {
        Self::kept(app)
            .map(|kept| kept.favorites.as_slice())
            .unwrap_or_default()
    }

    /// The name of the favorite a tab has, when it has one.
    pub fn of_tab(pane_group: &PaneGroup, app: &AppContext) -> Option<String> {
        let kept = Self::kept(app).filter(|kept| !kept.favorites.is_empty())?;
        let shown = Shown::of(pane_group, app);
        let favorite = kept.of(&shown.name, shown.session.as_deref())?;
        Some(favorite.name.clone())
    }

    /// Whether a tab is starred. Asked for a row whenever it is drawn.
    pub fn has_tab(pane_group: &PaneGroup, app: &AppContext) -> bool {
        Self::of_tab(pane_group, app).is_some()
    }

    /// Stars the tab that shows `shown`, or takes its star away.
    pub fn set(&mut self, shown: Shown, favorite: bool, ctx: &mut ModelContext<Self>) {
        if !favorite {
            self.change(
                move |kept| kept.remove_of(&shown.name, shown.session.as_deref()),
                ctx,
            );
            return;
        }
        #[cfg(all(feature = "local_fs", unix))]
        if let Some(pane) = shown.unknown {
            self.add_looked_for(shown, pane, ctx);
            return;
        }
        self.add(shown, ctx);
    }

    fn add(&mut self, shown: Shown, ctx: &mut ModelContext<Self>) {
        let Some(favorite) = Favorite::new(&shown.name, shown.session.as_deref()) else {
            return;
        };
        self.change(
            move |kept| {
                if kept.add(favorite, None).is_err() {
                    log::warn!("there are {MOST} favorites already");
                }
            },
            ctx,
        );
    }

    /// Stars a tab whose session is not known yet: looks first which one its pane shows, as
    /// for a client that asks for the sessions, the ones of other machines included. A phone
    /// stars the tab by that session and its name.
    #[cfg(all(feature = "local_fs", unix))]
    fn add_looked_for(&mut self, shown: Shown, pane: PaneId, ctx: &mut ModelContext<Self>) {
        use crate::local_control::shown as panes_shown;

        let panes = panes_shown::panes(ctx);
        let pane = pane.to_string();
        ctx.spawn(
            async move {
                let wanted = panes_shown::Wanted {
                    far: true,
                    named: false,
                };
                let looked =
                    tokio::task::spawn_blocking(move || panes_shown::look(panes, wanted)).await;
                let places = looked.ok().flatten().map(|found| found.places);
                places
                    .into_iter()
                    .flatten()
                    .find(|place| place.pane == pane)
                    .map(|place| (place.name, place.session))
            },
            move |me, place, ctx| {
                let mut shown = shown;
                if let Some((name, session)) = place {
                    if !shown.own_name && !name.is_empty() {
                        shown.name = name;
                    }
                    shown.session = Some(session).filter(|session| !session.is_empty());
                }
                me.add(shown, ctx);
            },
        );
    }

    /// A starred tab got another name: its favorite `was` goes by `now`.
    pub fn renamed(&mut self, was: String, now: String, ctx: &mut ModelContext<Self>) {
        if Favorite::new(&now, None).is_none() {
            return;
        }
        self.change(move |kept| kept.rename(&was, &now), ctx);
    }

    /// Makes a change of the list: away from the app's thread when a file is written for it.
    fn change(
        &mut self,
        change: impl FnOnce(&mut Favorites) + Send + 'static,
        ctx: &mut ModelContext<Self>,
    ) {
        let store = self.store.clone();
        if !store.writes() {
            let ((), now) = store.change(change);
            self.took(now, ctx);
            return;
        }
        ctx.spawn(
            async move {
                tokio::task::spawn_blocking(move || store.change(change).1)
                    .await
                    .ok()
            },
            |me, now, ctx| {
                if let Some(now) = now {
                    me.took(now, ctx);
                }
            },
        );
    }
}

#[cfg(test)]
#[path = "favorites_tests.rs"]
mod tests;
