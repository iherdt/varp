use chrono::{Duration, TimeZone as _};

use super::*;

fn noon() -> DateTime<Local> {
    Local
        .with_ymd_and_hms(2026, 12, 16, 12, 0, 0)
        .single()
        .expect("one such moment")
}

fn session(index: usize, status: &str, ago: Option<Duration>, folder: &str) -> TabFacts {
    TabFacts {
        index,
        pinned: false,
        place: Some(SessionPlace {
            folder: folder.to_owned(),
            status: status.to_owned(),
            updated: ago.map(|ago| (noon() - ago).with_timezone(&Utc)),
        }),
        folder: Some(folder.to_owned()),
    }
}

fn shell(index: usize, folder: Option<&str>) -> TabFacts {
    TabFacts {
        index,
        pinned: false,
        place: None,
        folder: folder.map(str::to_owned),
    }
}

fn shown(tabs: Vec<TabFacts>, arrangement: VerticalTabsArrangement) -> Vec<(String, Vec<usize>)> {
    sections(tabs, arrangement, noon())
        .into_iter()
        .map(|section| (section.title.unwrap_or_default(), section.tabs))
        .collect()
}

fn expect(expected: &[(&str, &[usize])]) -> Vec<(String, Vec<usize>)> {
    expected
        .iter()
        .map(|(title, tabs)| ((*title).to_owned(), tabs.to_vec()))
        .collect()
}

#[test]
fn by_status_working_comes_first_and_the_latest_on_top() {
    let tabs = vec![
        shell(0, None),
        session(1, "idle", Some(Duration::hours(5)), "/a"),
        session(2, "busy", Some(Duration::minutes(9)), "/a"),
        session(3, "shell", Some(Duration::minutes(6)), "/a"),
        session(4, "idle", Some(Duration::minutes(4)), "/a"),
        session(5, "busy", Some(Duration::minutes(2)), "/a"),
        session(6, "", None, "/a"),
        shell(7, None),
    ];
    assert_eq!(
        shown(tabs, VerticalTabsArrangement::Status),
        expect(&[
            ("Working", &[5, 2]),
            ("Shell", &[3]),
            ("Idle", &[4, 1]),
            ("Sessions", &[6]),
            ("No session", &[0, 7]),
        ])
    );
}

#[test]
fn by_date_days_go_by_the_calendar() {
    let tabs = vec![
        session(0, "idle", Some(Duration::days(30)), "/a"),
        session(1, "idle", Some(Duration::days(7)), "/a"),
        // Less than a day ago, and yesterday all the same.
        session(2, "idle", Some(Duration::hours(13)), "/a"),
        session(3, "idle", Some(Duration::hours(11)), "/a"),
        shell(4, None),
        // A clock ahead of this one.
        session(5, "busy", Some(-Duration::hours(1)), "/a"),
    ];
    assert_eq!(
        shown(tabs, VerticalTabsArrangement::Date),
        expect(&[
            ("Today", &[5, 3]),
            ("Yesterday", &[2]),
            ("Previous 7 days", &[1]),
            ("Older", &[0]),
            ("No session", &[4]),
        ])
    );
}

#[test]
fn by_folder_one_home_is_the_other() {
    let tabs = vec![
        shell(0, None),
        session(1, "idle", Some(Duration::hours(1)), "/Users/one/Base"),
        shell(2, Some("/home/two/Base")),
        shell(3, Some("/Users/one")),
        shell(4, Some("/opt/Ace")),
    ];
    assert_eq!(
        shown(tabs, VerticalTabsArrangement::Folder),
        expect(&[
            ("/opt/Ace", &[4]),
            ("~", &[3]),
            ("~/Base", &[1, 2]),
            ("No folder", &[0]),
        ])
    );
}

#[test]
fn pinned_tabs_stay_on_top_in_their_order() {
    let mut first = session(0, "idle", Some(Duration::hours(9)), "/a");
    first.pinned = true;
    let mut second = session(1, "busy", Some(Duration::minutes(1)), "/a");
    second.pinned = true;
    let tabs = vec![
        first,
        second,
        session(2, "busy", Some(Duration::minutes(2)), "/a"),
    ];
    assert_eq!(
        shown(tabs, VerticalTabsArrangement::Status),
        expect(&[("Pinned", &[0, 1]), ("Working", &[2])])
    );
}

#[test]
fn without_sections_it_is_one_list() {
    let tabs = vec![shell(3, None), shell(5, None)];
    let sections = sections(tabs, VerticalTabsArrangement::None, noon());
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].title, None);
    assert_eq!(sections[0].tabs, [3, 5]);
}

#[test]
fn ages_are_short() {
    let now = noon().with_timezone(&Utc);
    let of = |ago| age(now - ago, now);
    assert_eq!(of(Duration::seconds(59)), "now");
    assert_eq!(of(Duration::minutes(2)), "2m");
    assert_eq!(of(Duration::hours(23)), "23h");
    assert_eq!(of(Duration::days(3)), "3d");
    assert_eq!(of(-Duration::hours(1)), "now");
}
