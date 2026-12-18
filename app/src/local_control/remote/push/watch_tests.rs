use super::*;

const S: u64 = 1000;
const T0: u64 = 1_800_000_000_000;

fn one(doing: Doing) -> Vec<(String, Option<Doing>, u64)> {
    vec![("a".to_owned(), Some(doing), 0)]
}

fn ask() -> Vec<Due> {
    vec![Due::Ask {
        session: "a".to_owned(),
    }]
}

fn done(worked: u64) -> Vec<Due> {
    vec![Due::Done {
        session: "a".to_owned(),
        worked,
    }]
}

#[test]
fn an_agent_that_asks_is_told_once_when_it_has_asked_for_a_while() {
    let mut watch = Watch::default();
    assert_eq!(watch.step(T0, &one(Doing::Working), || true), vec![]);
    assert_eq!(watch.step(T0 + 5 * S, &one(Doing::Asking), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 10 * S, &one(Doing::Asking), || true),
        vec![]
    );
    assert_eq!(watch.step(T0 + 15 * S, &one(Doing::Asking), || true), ask());
    assert_eq!(
        watch.step(T0 + 20 * S, &one(Doing::Asking), || true),
        vec![]
    );
    // It goes on and asks again: that is a new question.
    assert_eq!(
        watch.step(T0 + 25 * S, &one(Doing::Working), || true),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 30 * S, &one(Doing::Asking), || true),
        vec![]
    );
    assert_eq!(watch.step(T0 + 40 * S, &one(Doing::Asking), || true), ask());
}

#[test]
fn a_question_that_is_answered_at_once_is_not_told() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Working), || true);
    assert_eq!(watch.step(T0 + 5 * S, &one(Doing::Asking), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 10 * S, &one(Doing::Working), || true),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 60 * S, &one(Doing::Working), || true),
        vec![]
    );
}

#[test]
fn a_question_waits_until_the_person_is_away() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Working), || false);
    watch.step(T0 + 5 * S, &one(Doing::Asking), || false);
    assert_eq!(
        watch.step(T0 + 60 * S, &one(Doing::Asking), || false),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 3600 * S, &one(Doing::Asking), || false),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 3605 * S, &one(Doing::Asking), || true),
        ask()
    );
    assert_eq!(
        watch.step(T0 + 3610 * S, &one(Doing::Asking), || true),
        vec![]
    );
}

#[test]
fn a_finished_agent_is_told_with_how_long_it_worked() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Idle), || true);
    assert_eq!(
        watch.step(T0 + 5 * S, &one(Doing::Working), || true),
        vec![]
    );
    // A question in between belongs to the same turn.
    assert_eq!(
        watch.step(T0 + 50 * S, &one(Doing::Asking), || true),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 55 * S, &one(Doing::Working), || true),
        vec![]
    );
    assert_eq!(watch.step(T0 + 125 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 130 * S, &one(Doing::Idle), || true),
        done(120)
    );
    assert_eq!(watch.step(T0 + 135 * S, &one(Doing::Idle), || true), vec![]);
}

#[test]
fn an_agent_that_goes_straight_on_has_not_finished() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Idle), || true);
    watch.step(T0 + 5 * S, &one(Doing::Working), || true);
    assert_eq!(watch.step(T0 + 100 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 103 * S, &one(Doing::Working), || true),
        vec![]
    );
    assert_eq!(
        watch.step(T0 + 110 * S, &one(Doing::Working), || true),
        vec![]
    );
    // The next end counts from the new start.
    assert_eq!(watch.step(T0 + 203 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 208 * S, &one(Doing::Idle), || true),
        done(100)
    );
}

#[test]
fn an_agent_that_finished_while_the_person_was_there_is_not_told_later() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Idle), || false);
    watch.step(T0 + 5 * S, &one(Doing::Working), || false);
    watch.step(T0 + 105 * S, &one(Doing::Idle), || false);
    assert_eq!(
        watch.step(T0 + 110 * S, &one(Doing::Idle), || false),
        vec![]
    );
    assert_eq!(watch.step(T0 + 115 * S, &one(Doing::Idle), || true), vec![]);
    // The person left while it worked: told.
    watch.step(T0 + 120 * S, &one(Doing::Working), || false);
    watch.step(T0 + 220 * S, &one(Doing::Idle), || true);
    assert_eq!(
        watch.step(T0 + 225 * S, &one(Doing::Idle), || true),
        done(100)
    );
}

#[test]
fn what_was_so_when_it_was_first_seen_is_not_told() {
    // It asked before the app ran.
    let mut watch = Watch::default();
    assert_eq!(watch.step(T0, &one(Doing::Asking), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 60 * S, &one(Doing::Asking), || true),
        vec![]
    );
    // It worked before the app ran: the record says since when.
    let mut watch = Watch::default();
    let working = vec![("a".to_owned(), Some(Doing::Working), T0 - 300 * S)];
    assert_eq!(watch.step(T0, &working, || true), vec![]);
    assert_eq!(watch.step(T0 + 5 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 10 * S, &one(Doing::Idle), || true),
        done(305)
    );
}

#[test]
fn a_session_that_ends_is_forgotten_and_one_that_says_nothing_keeps_its_place() {
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Idle), || true);
    watch.step(T0 + 5 * S, &one(Doing::Working), || true);
    // Not known for a look: nothing changes.
    let unknown = vec![("a".to_owned(), None, 0)];
    assert_eq!(watch.step(T0 + 50 * S, &unknown, || true), vec![]);
    assert_eq!(watch.step(T0 + 95 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(
        watch.step(T0 + 100 * S, &one(Doing::Idle), || true),
        done(90)
    );
    // It ends while it works: nothing to tell, and a new one of that name
    // starts afresh.
    watch.step(T0 + 105 * S, &one(Doing::Working), || true);
    assert_eq!(watch.step(T0 + 110 * S, &[], || true), vec![]);
    assert_eq!(watch.step(T0 + 115 * S, &one(Doing::Idle), || true), vec![]);
    assert_eq!(watch.step(T0 + 125 * S, &one(Doing::Idle), || true), vec![]);
}

#[test]
fn whether_somebody_is_there_is_asked_only_when_it_matters() {
    use std::cell::Cell;
    let asked = Cell::new(0);
    let away = || {
        asked.set(asked.get() + 1);
        true
    };
    let mut watch = Watch::default();
    let two = |doing| {
        vec![
            ("a".to_owned(), Some(doing), 0),
            ("b".to_owned(), Some(doing), 0),
        ]
    };
    watch.step(T0, &two(Doing::Working), away);
    watch.step(T0 + 5 * S, &two(Doing::Asking), away);
    watch.step(T0 + 10 * S, &two(Doing::Asking), away);
    assert_eq!(asked.get(), 0);
    // Two questions are due at once: asked once.
    assert_eq!(watch.step(T0 + 15 * S, &two(Doing::Asking), away).len(), 2);
    assert_eq!(asked.get(), 1);
    watch.step(T0 + 20 * S, &two(Doing::Asking), away);
    assert_eq!(asked.get(), 1);
}

#[test]
fn the_words_of_the_tab_list() {
    assert_eq!(Doing::of("busy"), Some(Doing::Working));
    assert_eq!(Doing::of("idle"), Some(Doing::Idle));
    assert_eq!(Doing::of("waiting"), Some(Doing::Asking));
    assert_eq!(Doing::of("shell"), None);
    assert_eq!(Doing::of(""), None);
}
