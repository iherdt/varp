//! Tests for the favorites: the list, the file it is kept in, and which tab has a star.

use std::os::unix::fs::PermissionsExt as _;

use super::*;

fn favorite(name: &str, session: Option<&str>) -> Favorite {
    Favorite::new(name, session).expect("a favorite")
}

fn names(kept: &Favorites) -> Vec<&str> {
    kept.favorites
        .iter()
        .map(|favorite| favorite.name.as_str())
        .collect()
}

fn file_in(folder: &tempfile::TempDir) -> PathBuf {
    folder.path().join(".varp").join(FILE)
}

/// Adds one of that name at the end, and says the list's version afterwards.
fn add(store: &Store, name: &str) -> u64 {
    let (added, now) = store.change(|kept| kept.add(favorite(name, None), None));
    assert_eq!(added, Ok(()));
    now.version
}

#[test]
fn the_list_is_in_the_persons_order_and_counts_its_changes() {
    let folder = tempfile::tempdir().unwrap();
    let store = Store::open(Some(file_in(&folder)));
    assert_eq!(*store.said(), Favorites::default());

    assert_eq!(add(&store, "FERN"), 1);
    assert_eq!(add(&store, "PINE"), 2);
    assert_eq!(add(&store, "MAPLE"), 3);
    // At a place: the others move on. Past the end is the end.
    let (_, now) = store.change(|kept| kept.add(favorite("ASH", None), Some(1)));
    assert_eq!(
        (names(&now), now.version),
        (vec!["FERN", "ASH", "PINE", "MAPLE"], 4)
    );
    let (_, now) = store.change(|kept| kept.add(favorite("BIRCH", None), Some(99)));
    assert_eq!(names(&now).last(), Some(&"BIRCH"));
    assert_eq!(now.version, 5);

    // One that is there is not added again, wherever it is asked to go: nothing changes.
    let (added, now) = store.change(|kept| kept.add(favorite("FERN", Some("s-fern")), Some(3)));
    assert_eq!(added, Ok(()));
    assert_eq!((names(&now)[0], now.version), ("FERN", 5));
    assert_eq!(now.favorites[0].session, None);

    // Taken away, and taken away again.
    let ((), now) = store.change(|kept| kept.remove("PINE"));
    assert_eq!(
        (names(&now), now.version),
        (vec!["FERN", "ASH", "MAPLE", "BIRCH"], 6)
    );
    let ((), now) = store.change(|kept| kept.remove("PINE"));
    assert_eq!(now.version, 6);

    // To another place: the place it has afterwards. Twice is the same as once.
    let ((), now) = store.change(|kept| kept.move_to("BIRCH", 0));
    assert_eq!(
        (names(&now), now.version),
        (vec!["BIRCH", "FERN", "ASH", "MAPLE"], 7)
    );
    let ((), now) = store.change(|kept| kept.move_to("BIRCH", 0));
    assert_eq!(now.version, 7);
    let ((), now) = store.change(|kept| kept.move_to("FERN", 99));
    assert_eq!(
        (names(&now), now.version),
        (vec!["BIRCH", "ASH", "MAPLE", "FERN"], 8)
    );
    // One that is not there is not moved.
    let ((), now) = store.change(|kept| kept.move_to("PINE", 0));
    assert_eq!(now.version, 8);
    assert_eq!(*store.said(), *now);
}

#[test]
fn a_second_store_on_the_same_file_has_the_same_list() {
    let folder = tempfile::tempdir().unwrap();
    let file = file_in(&folder);
    let store = Store::open(Some(file.clone()));
    add(&store, "FERN");
    let (added, _) = store.change(|kept| kept.add(favorite("PINE", Some("s-pine")), None));
    assert_eq!(added, Ok(()));
    store.change(|kept| kept.move_to("PINE", 0));

    let second = Store::open(Some(file.clone()));
    assert_eq!(*second.said(), *store.said());
    assert_eq!(second.said().version, 3);
    assert_eq!(
        second.said().favorites,
        [favorite("PINE", Some("s-pine")), favorite("FERN", None)]
    );

    // For the owner only, and nothing is left beside it.
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&file), 0o600);
    assert_eq!(mode(file.parent().unwrap()), 0o700);
    let beside: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(beside, [FILE]);
    // As a client reads it.
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        written,
        serde_json::json!({ "version": 3, "favorites": [
            { "name": "PINE", "session": "s-pine" },
            { "name": "FERN" },
        ]})
    );
}

#[test]
fn a_file_that_is_missing_or_broken_means_that_nothing_is_starred() {
    let folder = tempfile::tempdir().unwrap();
    let file = file_in(&folder);
    assert_eq!(
        *Store::open(Some(file.clone())).said(),
        Favorites::default()
    );

    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    for broken in [
        "",
        "{\"version\": 7, \"favorites\": [{\"name\"",
        "[1, 2]",
        "nothing",
    ] {
        std::fs::write(&file, broken).unwrap();
        let store = Store::open(Some(file.clone()));
        assert_eq!(*store.said(), Favorites::default(), "{broken:?}");
    }
    // And the next star is kept as the first.
    let store = Store::open(Some(file.clone()));
    assert_eq!(add(&store, "FERN"), 1);
    assert_eq!(names(&Store::open(Some(file.clone())).said()), ["FERN"]);

    // What could not have been put there is left out: a name twice, no name, one too many.
    let mut said: Vec<_> = (0..MOST + 20)
        .map(|at| serde_json::json!({ "name": format!("TREE {at}") }))
        .collect();
    said.insert(
        1,
        serde_json::json!({ "name": "TREE 0", "session": "s-other" }),
    );
    said.insert(2, serde_json::json!({ "name": "" }));
    let written = serde_json::json!({ "version": 41, "favorites": said });
    std::fs::write(&file, written.to_string()).unwrap();
    let kept = Store::open(Some(file)).said();
    assert_eq!(kept.version, 41);
    assert_eq!(kept.favorites.len(), MOST);
    assert_eq!(names(&kept)[..3], ["TREE 0", "TREE 1", "TREE 2"]);
    assert_eq!(kept.favorites[0].session, None);
}

#[test]
fn no_more_than_the_most_are_kept() {
    let store = Store::open(None);
    let many = (0..MOST - 1).map(|at| favorite(&format!("TREE {at}"), None));
    let (merged, now) = store.change(|kept| kept.merge(many));
    assert_eq!(
        merged,
        Merged {
            added: MOST - 1,
            left_out: 0
        }
    );
    assert_eq!(now.version, 1);

    assert_eq!(add(&store, "FERN"), 2);
    let (added, now) = store.change(|kept| kept.add(favorite("PINE", None), Some(0)));
    assert_eq!(added, Err(Full));
    assert_eq!((now.favorites.len(), now.version), (MOST, 2));
    // One that is there is still no error.
    let (added, _) = store.change(|kept| kept.add(favorite("FERN", None), None));
    assert_eq!(added, Ok(()));

    // Handed over: what is there is there, and for the others there is no room.
    let handed_over = [
        favorite("FERN", None),
        favorite("PINE", None),
        favorite("ASH", None),
    ];
    let (merged, now) = store.change(|kept| kept.merge(handed_over));
    assert_eq!(
        merged,
        Merged {
            added: 0,
            left_out: 2
        }
    );
    assert_eq!(now.version, 2);
    // With room again, one of them is taken.
    store.change(|kept| kept.remove("TREE 3"));
    let (added, now) = store.change(|kept| kept.add(favorite("PINE", None), Some(0)));
    assert_eq!(added, Ok(()));
    assert_eq!(
        (names(&now)[0], now.favorites.len(), now.version),
        ("PINE", MOST, 4)
    );
}

#[test]
fn a_favorite_goes_by_another_name() {
    let store = Store::open(None);
    store.change(|kept| {
        kept.merge([
            favorite("FERN", Some("s-fern")),
            favorite("PINE", None),
            favorite("MAPLE", Some("s-maple")),
            favorite("ASH", None),
        ])
    });

    // In its place, with its session.
    let ((), now) = store.change(|kept| kept.rename("FERN", "BIRCH"));
    assert_eq!(
        (names(&now), now.version),
        (vec!["BIRCH", "PINE", "MAPLE", "ASH"], 2)
    );
    assert_eq!(now.favorites[0].session.as_deref(), Some("s-fern"));
    // Again, there is none of the old name: nothing changes. Nor by the name it has.
    let ((), now) = store.change(|kept| kept.rename("FERN", "BIRCH"));
    assert_eq!(now.version, 2);
    let ((), now) = store.change(|kept| kept.rename("PINE", "PINE"));
    assert_eq!(now.version, 2);

    // A name another one has: the two become one, where the renamed one is, with its session.
    let ((), now) = store.change(|kept| kept.rename("MAPLE", "BIRCH"));
    assert_eq!(
        (names(&now), now.version),
        (vec!["PINE", "BIRCH", "ASH"], 3)
    );
    assert_eq!(now.favorites[1].session.as_deref(), Some("s-maple"));
    // One without a session takes the one of the other.
    let ((), now) = store.change(|kept| kept.rename("ASH", "BIRCH"));
    assert_eq!(names(&now), ["PINE", "BIRCH"]);
    assert_eq!(now.favorites[1].session.as_deref(), Some("s-maple"));
    let ((), now) = store.change(|kept| kept.rename("BIRCH", "PINE"));
    assert_eq!(now.favorites, [favorite("PINE", Some("s-maple"))]);
}

#[test]
fn a_list_that_is_handed_over_adds_what_is_missing() {
    let store = Store::open(None);
    store.change(|kept| kept.merge([favorite("FERN", Some("s-fern")), favorite("PINE", None)]));
    let handed_over = || {
        [
            favorite("MAPLE", Some("s-maple")),
            // Here already, by its name: it stays as it is here.
            favorite("PINE", Some("s-pine")),
            // And by its session: the same tab, starred under the name it had before.
            favorite("ASH", Some("s-fern")),
            favorite("BIRCH", None),
            // Twice in the list itself.
            favorite("MAPLE", None),
        ]
    };
    let (merged, now) = store.change(|kept| kept.merge(handed_over()));
    assert_eq!(
        merged,
        Merged {
            added: 2,
            left_out: 0
        }
    );
    // Its own first, in their order; then the new ones, in theirs.
    assert_eq!(
        (names(&now), now.version),
        (vec!["FERN", "PINE", "MAPLE", "BIRCH"], 2)
    );
    assert_eq!(now.favorites[1].session, None);
    assert_eq!(now.favorites[2].session.as_deref(), Some("s-maple"));

    // Twice is the same as once.
    let (merged, again) = store.change(|kept| kept.merge(handed_over()));
    assert_eq!(merged, Merged::default());
    assert_eq!(*again, *now);
}

#[test]
fn a_favorite_matches_a_tab_by_its_session_or_by_its_name() {
    let fern = favorite("FERN", Some("s-fern"));
    // By the name, whatever the tab shows; two tabs of that name both have the star.
    assert!(fern.matches("FERN", None));
    assert!(fern.matches("FERN", Some("s-other")));
    // By the session, after the tab got another name.
    assert!(fern.matches("PINE", Some("s-fern")));
    assert!(!fern.matches("PINE", Some("s-pine")));
    assert!(!fern.matches("PINE", None));
    assert!(!fern.matches("fern", None));

    // One without a session goes by its name only. An empty session is none.
    let plain = favorite("FERN", Some(""));
    assert_eq!(plain.session, None);
    assert!(plain.matches("FERN", Some("s-fern")));
    assert!(!plain.matches("PINE", Some("")));
    assert!(!plain.matches("PINE", None));

    // The first one that matches is the tab's.
    let mut kept = Favorites::default();
    kept.merge([
        favorite("PINE", None),
        fern.clone(),
        favorite("MAPLE", None),
    ]);
    assert_eq!(kept.of("MAPLE", Some("s-fern")), Some(&fern));
    assert_eq!(
        kept.of("PINE", Some("s-fern"))
            .map(|found| found.name.as_str()),
        Some("PINE")
    );
    assert_eq!(kept.of("ASH", Some("s-ash")), None);
    // Its star goes: every favorite that matches it.
    kept.remove_of("PINE", Some("s-fern"));
    assert_eq!(names(&kept), ["MAPLE"]);
}

#[test]
fn what_a_tab_is_starred_as() {
    let title = || "~/garden".to_owned();
    assert_eq!(name_of(Some("FERN"), Some("PINE"), title), "FERN");
    assert_eq!(name_of(None, Some("PINE"), title), "PINE");
    assert_eq!(name_of(Some(""), Some("PINE"), title), "PINE");
    assert_eq!(name_of(None, None, title), "~/garden");
    assert_eq!(name_of(Some(""), Some(""), title), "~/garden");
    // The title is asked for only where it is needed.
    let never = || -> String { panic!("the title is not needed") };
    assert_eq!(name_of(Some("FERN"), None, never), "FERN");
}

#[test]
fn a_name_is_kept_as_it_is_and_has_its_limits() {
    assert_eq!(favorite("the garden ", None).name, "the garden ");
    assert_eq!(Favorite::new("", None), None);
    assert_eq!(Favorite::new("  ", None), None);
    let long = "a".repeat(LONGEST);
    assert!(Favorite::new(&long, Some(&long)).is_some());
    assert_eq!(Favorite::new(&format!("{long}a"), None), None);
    assert_eq!(Favorite::new("FERN", Some(&format!("{long}a"))), None);
    // Counted in characters.
    assert!(Favorite::new(&"ä".repeat(LONGEST), None).is_some());
}

#[test]
fn whoever_follows_hears_of_a_change_and_of_nothing_else() {
    let store = Store::open(None);
    let mut follows = store.follow();
    assert!(!follows.has_changed().unwrap());

    add(&store, "FERN");
    assert!(follows.has_changed().unwrap());
    let heard = follows.borrow_and_update().clone();
    assert_eq!((names(&heard), heard.version), (vec!["FERN"], 1));

    // Nothing changed: nothing is said, and nothing is written.
    add(&store, "FERN");
    store.change(|kept| kept.remove("PINE"));
    assert!(!follows.has_changed().unwrap());
    assert!(!store.writes());
}
