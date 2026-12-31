//! Tests for what a client does with the favorites.

use std::time::Duration;

use super::*;

/// The answer to `op`.
fn ask(store: &Store, op: &str, args: Value) -> Value {
    op_on(store, op, &args).unwrap_or_else(|refused| panic!("{op}: {}", refused.message))
}

/// The code `op` is refused with.
fn refused(store: &Store, op: &str, args: Value) -> &'static str {
    op_on(store, op, &args).expect_err("it is refused").code
}

fn names(answer: &Value) -> Vec<&str> {
    let favorites = answer["favorites"].as_array().expect("the list");
    favorites
        .iter()
        .map(|favorite| favorite["name"].as_str().expect("a name"))
        .collect()
}

/// A store with FERN (and its session), PINE and MAPLE, at version 3.
fn three() -> Store {
    let store = Store::open(None);
    ask(
        &store,
        "favorites.add",
        json!({ "name": "FERN", "session": "s-fern" }),
    );
    ask(&store, "favorites.add", json!({ "name": "PINE" }));
    ask(&store, "favorites.add", json!({ "name": "MAPLE" }));
    store
}

#[test]
fn hello_names_the_operations() {
    let hello = super::super::ops::hello();
    let named = hello["operations"].as_array().expect("the operations");
    for op in [
        "favorites",
        "favorites.add",
        "favorites.remove",
        "favorites.move",
        "favorites.rename",
        "favorites.merge",
    ] {
        assert!(named.iter().any(|name| name == op), "{op}");
        assert!(is_op(op), "{op}");
    }
    assert!(!is_op("favorites.clear"));
    assert!(!is_op("favorite"));
    assert_eq!(
        refused(&Store::open(None), "favorites.clear", json!({})),
        "unknown_op"
    );
}

#[test]
fn the_list_is_read_with_its_version() {
    let store = Store::open(None);
    assert_eq!(
        ask(&store, "favorites", json!({})),
        json!({ "version": 0, "favorites": [] })
    );
    let store = three();
    assert_eq!(
        ask(&store, "favorites", Value::Null),
        json!({ "version": 3, "favorites": [
            { "name": "FERN", "session": "s-fern" },
            { "name": "PINE" },
            { "name": "MAPLE" },
        ]})
    );
}

#[test]
fn one_is_added_at_the_end_or_at_a_place() {
    let store = three();
    let added = ask(
        &store,
        "favorites.add",
        json!({ "name": "ASH", "session": "s-ash" }),
    );
    assert_eq!(names(&added), ["FERN", "PINE", "MAPLE", "ASH"]);
    assert_eq!(
        (&added["version"], &added["changed"]),
        (&json!(4), &json!(true))
    );
    assert_eq!(
        added["favorites"][3],
        json!({ "name": "ASH", "session": "s-ash" })
    );

    let added = ask(&store, "favorites.add", json!({ "name": "BIRCH", "at": 1 }));
    assert_eq!(names(&added), ["FERN", "BIRCH", "PINE", "MAPLE", "ASH"]);
    assert_eq!(added["version"], 5);

    // Again: it is there, and nothing changes, wherever it is asked to go.
    let again = ask(&store, "favorites.add", json!({ "name": "BIRCH", "at": 4 }));
    assert_eq!(names(&again), names(&added));
    assert_eq!(
        (&again["version"], &again["changed"]),
        (&json!(5), &json!(false))
    );
    // An empty session is none.
    let plain = ask(
        &store,
        "favorites.add",
        json!({ "name": "OAK", "session": "", "at": 99 }),
    );
    assert_eq!(plain["favorites"][5], json!({ "name": "OAK" }));

    for wrong in [
        json!({}),
        json!({ "name": "" }),
        json!({ "name": 7 }),
        json!({ "name": "ELM", "session": 7 }),
        json!({ "name": "ELM", "at": -1 }),
        json!({ "name": "ELM", "at": "first" }),
        json!({ "name": "a".repeat(LONGEST + 1) }),
    ] {
        assert_eq!(
            refused(&store, "favorites.add", wrong.clone()),
            "bad_request",
            "{wrong}"
        );
    }
    assert_eq!(ask(&store, "favorites", json!({}))["version"], 6);
}

#[test]
fn one_is_removed_by_its_name() {
    let store = three();
    let removed = ask(&store, "favorites.remove", json!({ "name": "PINE" }));
    assert_eq!(names(&removed), ["FERN", "MAPLE"]);
    assert_eq!(
        (&removed["version"], &removed["changed"]),
        (&json!(4), &json!(true))
    );
    // Again: there is none, and that is no error.
    let again = ask(&store, "favorites.remove", json!({ "name": "PINE" }));
    assert_eq!(names(&again), ["FERN", "MAPLE"]);
    assert_eq!(
        (&again["version"], &again["changed"]),
        (&json!(4), &json!(false))
    );
    assert_eq!(
        refused(&store, "favorites.remove", json!({})),
        "bad_request"
    );
}

#[test]
fn one_is_moved_to_another_place() {
    let store = three();
    let moved = ask(
        &store,
        "favorites.move",
        json!({ "name": "MAPLE", "to": 0 }),
    );
    assert_eq!(names(&moved), ["MAPLE", "FERN", "PINE"]);
    assert_eq!(
        (&moved["version"], &moved["changed"]),
        (&json!(4), &json!(true))
    );
    let again = ask(
        &store,
        "favorites.move",
        json!({ "name": "MAPLE", "to": 0 }),
    );
    assert_eq!(
        (&again["version"], &again["changed"]),
        (&json!(4), &json!(false))
    );
    // The place is the one it has afterwards; past the end is the end.
    let moved = ask(
        &store,
        "favorites.move",
        json!({ "name": "MAPLE", "to": 1 }),
    );
    assert_eq!(names(&moved), ["FERN", "MAPLE", "PINE"]);
    let moved = ask(&store, "favorites.move", json!({ "name": "FERN", "to": 7 }));
    assert_eq!(names(&moved), ["MAPLE", "PINE", "FERN"]);
    // One that is not there: nothing changes.
    let none = ask(&store, "favorites.move", json!({ "name": "ASH", "to": 0 }));
    assert_eq!(
        (names(&none), &none["changed"]),
        (names(&moved), &json!(false))
    );
    assert_eq!(
        refused(&store, "favorites.move", json!({ "name": "FERN" })),
        "bad_request"
    );
    assert_eq!(
        refused(&store, "favorites.move", json!({ "to": 1 })),
        "bad_request"
    );
}

#[test]
fn one_is_renamed_and_two_of_a_name_become_one() {
    let store = three();
    let renamed = ask(
        &store,
        "favorites.rename",
        json!({ "name": "FERN", "to": "ASH" }),
    );
    assert_eq!(names(&renamed), ["ASH", "PINE", "MAPLE"]);
    assert_eq!(
        renamed["favorites"][0],
        json!({ "name": "ASH", "session": "s-fern" })
    );
    assert_eq!(
        (&renamed["version"], &renamed["changed"]),
        (&json!(4), &json!(true))
    );
    // Again: none has the old name any more.
    let again = ask(
        &store,
        "favorites.rename",
        json!({ "name": "FERN", "to": "ASH" }),
    );
    assert_eq!(
        (&again["version"], &again["changed"]),
        (&json!(4), &json!(false))
    );

    // To a name another one has.
    let one = ask(
        &store,
        "favorites.rename",
        json!({ "name": "MAPLE", "to": "ASH" }),
    );
    assert_eq!(names(&one), ["PINE", "ASH"]);
    assert_eq!(
        one["favorites"][1],
        json!({ "name": "ASH", "session": "s-fern" })
    );

    for wrong in [
        json!({ "name": "PINE" }),
        json!({ "name": "PINE", "to": "" }),
        json!({ "to": "ASH" }),
    ] {
        assert_eq!(
            refused(&store, "favorites.rename", wrong.clone()),
            "bad_request",
            "{wrong}"
        );
    }
}

#[test]
fn a_list_is_handed_over_and_twice_is_the_same_as_once() {
    let store = three();
    let handed_over = json!({ "favorites": [
        { "name": "ASH", "session": "s-ash" },
        { "name": "PINE", "session": "s-pine" },
        { "name": "BIRCH" },
        // The tab that FERN is here: it was starred there under an earlier name.
        { "name": "OAK", "session": "s-fern" },
        // Not one that can be kept: it is left out, and the others are taken.
        { "session": "s-none" },
    ]});
    let merged = ask(&store, "favorites.merge", handed_over.clone());
    // The computer's own first, as they were; then the new ones in the client's order.
    assert_eq!(names(&merged), ["FERN", "PINE", "MAPLE", "ASH", "BIRCH"]);
    assert_eq!(merged["favorites"][1], json!({ "name": "PINE" }));
    assert_eq!(
        merged["favorites"][3],
        json!({ "name": "ASH", "session": "s-ash" })
    );
    assert_eq!(merged["version"], 4);
    assert_eq!(merged["changed"], true);
    assert_eq!(
        (&merged["added"], &merged["left_out"]),
        (&json!(2), &json!(1))
    );

    let again = ask(&store, "favorites.merge", handed_over);
    assert_eq!(names(&again), names(&merged));
    assert_eq!(again["version"], 4);
    assert_eq!(again["changed"], false);
    assert_eq!(again["added"], 0);

    // An empty list is fine; no list is not.
    let none = ask(&store, "favorites.merge", json!({ "favorites": [] }));
    assert_eq!(
        (&none["version"], &none["added"], &none["left_out"]),
        (&json!(4), &json!(0), &Value::Null)
    );
    assert_eq!(refused(&store, "favorites.merge", json!({})), "bad_request");
    assert_eq!(
        refused(&store, "favorites.merge", json!({ "favorites": "FERN" })),
        "bad_request"
    );
}

#[test]
fn a_full_list_takes_no_more() {
    let store = Store::open(None);
    let many: Vec<_> = (0..MOST + 3)
        .map(|at| json!({ "name": format!("TREE {at}") }))
        .collect();
    let merged = ask(&store, "favorites.merge", json!({ "favorites": many }));
    assert_eq!(merged["favorites"].as_array().unwrap().len(), MOST);
    assert_eq!(
        (&merged["added"], &merged["left_out"]),
        (&json!(MOST), &json!(3))
    );

    assert_eq!(
        refused(&store, "favorites.add", json!({ "name": "FERN" })),
        "full"
    );
    // One that is there is answered as ever.
    let there = ask(&store, "favorites.add", json!({ "name": "TREE 7" }));
    assert_eq!(
        (&there["version"], &there["changed"]),
        (&json!(1), &json!(false))
    );
}

/// The version of the list an event carries.
fn version(event: Option<Value>) -> Option<Value> {
    event.map(|event| event["data"]["version"].clone())
}

/// The event that came, or none within a moment.
async fn told(lines: &mut mpsc::Receiver<String>) -> Option<Value> {
    let line = tokio::time::timeout(Duration::from_millis(200), lines.recv()).await;
    Some(serde_json::from_str(&line.ok()??).expect("an event"))
}

#[tokio::test(start_paused = true)]
async fn every_client_is_told_a_change_with_the_whole_list() {
    let store = three();
    let (first_tx, mut first) = mpsc::channel(8);
    let (second_tx, mut second) = mpsc::channel(8);
    tokio::spawn(tell(store.follow(), first_tx));
    tokio::spawn(tell(store.follow(), second_tx));
    // A client that connects is sent nothing by itself.
    assert_eq!(told(&mut first).await, None);

    ask(&store, "favorites.remove", json!({ "name": "PINE" }));
    let event = json!({ "event": "favorites", "data": { "version": 4, "favorites": [
        { "name": "FERN", "session": "s-fern" },
        { "name": "MAPLE" },
    ]}});
    assert_eq!(told(&mut first).await, Some(event.clone()));
    assert_eq!(told(&mut second).await, Some(event));

    // What changes nothing is not told.
    ask(&store, "favorites.remove", json!({ "name": "PINE" }));
    ask(&store, "favorites.add", json!({ "name": "FERN" }));
    assert_eq!(told(&mut first).await, None);

    // Whoever changed it: the app itself changes the same list.
    store.change(|kept| kept.rename("MAPLE", "ASH"));
    let event = told(&mut second).await.expect("the event");
    assert_eq!(event["data"]["version"], 5);
    assert_eq!(names(&event["data"]), ["FERN", "ASH"]);
    assert_eq!(version(told(&mut first).await), Some(json!(5)));

    // One that came later hears of what changes from then on.
    let (late_tx, mut late) = mpsc::channel(8);
    tokio::spawn(tell(store.follow(), late_tx));
    assert_eq!(told(&mut late).await, None);
    ask(&store, "favorites.move", json!({ "name": "ASH", "to": 0 }));
    assert_eq!(version(told(&mut late).await), Some(json!(6)));
    assert_eq!(version(told(&mut second).await), Some(json!(6)));

    // A client that is gone ends what was told to it; the others hear on.
    drop(first);
    ask(&store, "favorites.add", json!({ "name": "BIRCH" }));
    assert_eq!(version(told(&mut second).await), Some(json!(7)));
    assert_eq!(version(told(&mut late).await), Some(json!(7)));
}
