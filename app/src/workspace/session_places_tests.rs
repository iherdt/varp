use warpui::App;

use super::*;
use crate::pane_group::TerminalPaneId;
use crate::workspace::tab_settings::VerticalTabsArrangement;

fn session(helpers: u32, lead: Option<bool>) -> SessionPlace {
    SessionPlace {
        status: "busy".to_owned(),
        helpers,
        lead,
        ..SessionPlace::default()
    }
}

#[test]
fn a_lead_always_has_its_badge_and_another_session_one_for_agents_at_work() {
    // A session that leads: with the number of its agents at work, and without a number
    // while none works.
    let fern = session(3, Some(true)).agents_badge();
    assert_eq!(fern, Some(AgentsBadge::Lead(3)));
    assert_eq!(fern.map(AgentsBadge::leads), Some(true));
    assert_eq!(fern.and_then(AgentsBadge::number), Some(3));
    let pine = session(0, Some(true)).agents_badge();
    assert_eq!(pine, Some(AgentsBadge::Lead(0)));
    assert_eq!(pine.map(AgentsBadge::leads), Some(true));
    assert_eq!(pine.and_then(AgentsBadge::number), None);

    // A session that does not lead, or of which no such thing is remembered: only while
    // agents work, with their number.
    let maple = session(2, Some(false)).agents_badge();
    assert_eq!(maple, Some(AgentsBadge::AtWork(2)));
    assert_eq!(maple.map(AgentsBadge::leads), Some(false));
    assert_eq!(maple.and_then(AgentsBadge::number), Some(2));
    assert_eq!(
        session(1, None).agents_badge(),
        Some(AgentsBadge::AtWork(1))
    );
    assert_eq!(session(0, Some(false)).agents_badge(), None);
    assert_eq!(session(0, None).agents_badge(), None);
}

#[test]
fn the_badge_says_that_a_session_leads_and_how_many_agents_work() {
    let words = |helpers, lead| {
        session(helpers, lead)
            .agents_badge()
            .map(AgentsBadge::words)
    };
    // A lead with agents at work, with one, and with none.
    assert_eq!(
        words(3, Some(true)).as_deref(),
        Some("Project · 3 threads at work")
    );
    assert_eq!(
        words(1, Some(true)).as_deref(),
        Some("Project · 1 thread at work")
    );
    assert_eq!(words(0, Some(true)).as_deref(), Some("Project"));
    // A session that does not lead.
    assert_eq!(words(3, Some(false)).as_deref(), Some("3 threads at work"));
    assert_eq!(words(1, None).as_deref(), Some("1 thread at work"));
    assert_eq!(words(0, Some(false)), None);
}

#[test]
fn the_menu_of_a_tab_offers_to_make_a_lead_or_to_end_it() {
    assert_eq!(
        session(0, Some(false)).lead_entry(),
        Some(("Make It a Project", true))
    );
    assert_eq!(
        session(2, Some(true)).lead_entry(),
        Some(("Remove from Projects", false))
    );
    // Nothing is remembered of the conversation: a session of another machine, or one
    // whose agent gives it no id. The menu has no entry, and the session does not lead.
    assert_eq!(session(2, None).lead_entry(), None);
    assert!(!session(2, None).leads());
    assert!(!session(0, Some(false)).leads());
    assert!(session(0, Some(true)).leads());
}

#[test]
fn a_refusal_is_said_as_a_note_with_its_reason() {
    assert_eq!(
        lead_refusal(true, "the agent is not at its prompt"),
        "Not made a project: the agent is not at its prompt."
    );
    assert_eq!(
        lead_refusal(
            false,
            "there is a message in the agent's input box that was not sent"
        ),
        "It is still a project: there is a message in the agent's input box that was not sent."
    );
    // A reason that ends in a full stop gets no second one, and none is no reason.
    assert_eq!(
        lead_refusal(true, "the tab is gone. "),
        "Not made a project: the tab is gone."
    );
    assert_eq!(lead_refusal(true, ""), "Not made a project just now.");
    assert_eq!(lead_refusal(false, " "), "It is still a project.");
}

#[test]
fn how_far_a_look_goes_by_what_the_panel_lists() {
    let view = |arrangement, sessions_only| TabsView {
        arrangement,
        sessions_only,
    };
    let groups = view(VerticalTabsArrangement::Groups, false);
    // The tabs across the top: no row marks anything.
    assert_eq!(Looks::of(groups, false), Looks::Not);
    assert_eq!(
        Looks::of(view(VerticalTabsArrangement::Status, true), false),
        Looks::Not
    );
    // The panel as the window has its tabs: the marks only.
    assert_eq!(Looks::of(groups, true), Looks::Marks);
    // Sessions only, or sorted by them: all of it.
    assert_eq!(
        Looks::of(view(VerticalTabsArrangement::Groups, true), true),
        Looks::All
    );
    for arrangement in [
        VerticalTabsArrangement::Date,
        VerticalTabsArrangement::Status,
        VerticalTabsArrangement::Folder,
        VerticalTabsArrangement::None,
    ] {
        assert_eq!(Looks::of(view(arrangement, false), true), Looks::All);
    }
    // And how often: every few seconds, less often behind other apps.
    assert_eq!(LOOK_EVERY, Duration::from_secs(5));
    assert_eq!(LOOK_EVERY_IN_BACKGROUND, Duration::from_secs(15));
}

#[test]
fn the_rows_are_drawn_again_only_for_another_mark() {
    let places = |all: &[(&str, SessionPlace)]| -> HashMap<String, SessionPlace> {
        all.iter()
            .map(|(pane, place)| ((*pane).to_owned(), place.clone()))
            .collect()
    };
    let before = places(&[
        ("7", session(2, Some(true))),
        ("3", session(0, Some(false))),
        ("5", session(1, None)),
    ]);
    assert_eq!(marks(&before), [("5", 1, false), ("7", 2, true)]);

    // What a row does not mark changes nothing: when the session last did something, what
    // it does, a session with nothing to mark that comes or goes.
    let mut later = before.clone();
    later.get_mut("7").unwrap().status = "idle".to_owned();
    later.get_mut("7").unwrap().updated = DateTime::from_timestamp(1_800_000_000, 0);
    later.remove("3");
    later.insert("9".to_owned(), session(0, None));
    assert_eq!(marks(&later), marks(&before));

    // Another count, a lead that ended, a session that is gone: each is another mark.
    let mut counted = before.clone();
    counted.get_mut("5").unwrap().helpers = 4;
    assert_ne!(marks(&counted), marks(&before));
    let mut ended = before.clone();
    ended.get_mut("7").unwrap().lead = Some(false);
    assert_eq!(marks(&ended), [("5", 1, false), ("7", 2, false)]);
    let mut gone = before.clone();
    gone.remove("5");
    assert_ne!(marks(&gone), marks(&before));
    assert!(marks(&HashMap::new()).is_empty());
}

#[test]
fn a_star_goes_by_which_session_a_pane_shows() {
    let place = |name: &str, session: &str| SessionPlace {
        name: name.to_owned(),
        session: session.to_owned(),
        ..SessionPlace::default()
    };
    let before: HashMap<String, SessionPlace> =
        [("7", place("FERN", "s-fern")), ("3", place("", "s-none"))]
            .into_iter()
            .map(|(pane, place)| (pane.to_owned(), place))
            .collect();
    assert_eq!(
        shows(&before),
        [("3", "", "s-none"), ("7", "FERN", "s-fern")]
    );

    // What the session does is nothing a star goes by.
    let mut later = before.clone();
    later.get_mut("7").unwrap().status = "busy".to_owned();
    later.get_mut("7").unwrap().helpers = 2;
    assert_eq!(shows(&later), shows(&before));

    // Another name, another session in the pane, a session that is gone: each may be
    // another star.
    let mut named = before.clone();
    named.get_mut("3").unwrap().name = "PINE".to_owned();
    assert_ne!(shows(&named), shows(&before));
    let mut other = before.clone();
    other.get_mut("7").unwrap().session = "s-maple".to_owned();
    assert_ne!(shows(&other), shows(&before));
    let mut gone = before.clone();
    gone.remove("3");
    assert_ne!(shows(&gone), shows(&before));
}

#[test]
fn what_is_kept_for_a_pane_is_what_its_row_shows() {
    App::test((), |mut app| async move {
        let fern: PaneId = TerminalPaneId::dummy_terminal_pane_id().into();
        // Before the model is there, and before anything was looked for: nothing.
        app.read(|ctx| assert!(SessionPlaces::of(fern, ctx).is_none()));
        app.add_singleton_model(|_| SessionPlaces::new_for_test());
        app.read(|ctx| {
            assert!(SessionPlaces::of(fern, ctx).is_none());
            assert!(!SessionPlaces::is_known(ctx));
        });

        app.update(|ctx| {
            SessionPlaces::handle(ctx).update(ctx, |places, ctx| {
                places.set_for_test([(fern, session(3, Some(true)))], ctx);
            });
        });
        app.read(|ctx| {
            let kept = SessionPlaces::of(fern, ctx).expect("the session of the pane");
            assert_eq!(kept.helpers, 3);
            assert!(kept.leads());
            assert_eq!(kept.agents_badge(), Some(AgentsBadge::Lead(3)));
            assert_eq!(kept.lead_entry(), Some(("Remove from Projects", false)));
        });

        // A test says what is known: nothing is looked for behind its back.
        app.update(|ctx| {
            SessionPlaces::handle(ctx).update(ctx, |places, ctx| {
                places.look_now(ctx);
                assert_eq!(places.round, 0);
                assert!(places.looking);
            });
        });
    });
}
