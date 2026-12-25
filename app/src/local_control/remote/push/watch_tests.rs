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

#[test]
fn what_did_not_get_out_is_due_again_for_as_long_as_it_is_so() {
    let asking = one(Doing::Asking);
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Working), || true);
    watch.step(T0 + 5 * S, &asking, || true);
    let due = watch.step(T0 + 15 * S, &asking, || true);
    assert_eq!(due, ask());
    // The relay was not reached: once more, after a pause.
    watch.again(&due[0], T0 + 16 * S);
    assert_eq!(watch.step(T0 + 20 * S, &asking, || true), vec![]);
    // The person is back at the Mac: it waits for them to go, as at first.
    assert_eq!(watch.step(T0 + 25 * S, &asking, || false), vec![]);
    assert_eq!(watch.step(T0 + 30 * S, &asking, || true), ask());
    // This time it got out: it is not told twice.
    assert_eq!(watch.step(T0 + 600 * S, &asking, || true), vec![]);
    // It goes on before one gets out: there is nothing to tell any more.
    watch.step(T0 + 605 * S, &one(Doing::Working), || true);
    watch.again(&due[0], T0 + 606 * S);
    assert_eq!(
        watch.step(T0 + 620 * S, &one(Doing::Working), || true),
        vec![]
    );
    // And the next question settles like any other.
    assert_eq!(watch.step(T0 + 625 * S, &asking, || true), vec![]);
    assert_eq!(watch.step(T0 + 630 * S, &asking, || true), vec![]);
    assert_eq!(watch.step(T0 + 635 * S, &asking, || true), ask());
}

#[test]
fn the_end_of_the_work_is_due_again_too() {
    let idle = one(Doing::Idle);
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Working), || true);
    watch.step(T0 + 100 * S, &idle, || true);
    assert_eq!(watch.step(T0 + 105 * S, &idle, || true), done(100));
    watch.again(&done(100)[0], T0 + 106 * S);
    assert_eq!(watch.step(T0 + 110 * S, &idle, || true), vec![]);
    assert_eq!(watch.step(T0 + 115 * S, &idle, || true), done(100));
    // The person came back before it got out: they see it.
    watch.again(&done(100)[0], T0 + 116 * S);
    assert_eq!(watch.step(T0 + 125 * S, &idle, || false), vec![]);
    assert_eq!(watch.step(T0 + 130 * S, &idle, || true), vec![]);
    // Another turn ended before the first one was given up: that is what is told.
    watch.step(T0 + 200 * S, &one(Doing::Working), || true);
    watch.step(T0 + 260 * S, &idle, || true);
    watch.again(&done(100)[0], T0 + 261 * S);
    assert_eq!(watch.step(T0 + 270 * S, &idle, || true), done(60));
    // A session that is gone, or was never there, is owed nothing.
    watch.step(T0 + 275 * S, &[], || true);
    watch.again(&done(60)[0], T0 + 276 * S);
    assert_eq!(watch.step(T0 + 280 * S, &idle, || true), vec![]);
}

#[test]
fn what_never_gets_out_is_tried_more_and_more_rarely_and_given_up_after_six_hours() {
    let asking = one(Doing::Asking);
    let mut watch = Watch::default();
    watch.step(T0, &one(Doing::Working), || true);
    let mut tries = Vec::new();
    // A look every five seconds, for ten hours, and the relay is never reached.
    for look in 1..=7200 {
        let now = T0 + look * 5 * S;
        for due in watch.step(now, &asking, || true) {
            tries.push(now);
            watch.again(&due, now);
        }
    }
    let gaps: Vec<u64> = tries.windows(2).map(|two| two[1] - two[0]).collect();
    assert_eq!(gaps[..3], [5 * S, 5 * S, 5 * S]);
    assert_eq!(gaps.iter().max(), Some(&(60 * S)));
    let lasted = tries[tries.len() - 1] - tries[0];
    assert!(
        (OWED_MOST..OWED_MOST + 61 * S).contains(&lasted),
        "{lasted}"
    );
    assert!(tries.len() < 400, "{}", tries.len());
}
