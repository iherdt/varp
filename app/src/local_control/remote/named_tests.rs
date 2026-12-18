use super::*;

#[test]
fn the_end_of_a_conversation_says_its_name_and_its_last_time() {
    let text = concat!(
        r#"{"type":"custom-title","customTitle":"OLD","sessionId":"1"}"#,
        "\n",
        r#"{"type":"user","timestamp":"2026-12-16T10:00:00.000Z","message":{"content":"a"}}"#,
        "\n",
        r#"{"type":"custom-title","customTitle":"HSBC","sessionId":"1"}"#,
        "\n",
        r#"{"type":"assistant","timestamp":"2026-12-16T10:00:05.250Z","message":{}}"#,
        "\n",
        r#"{"type":"agent-name","agentName":"HSBC","sessionId":"1"}"#,
        "\n",
    );
    assert_eq!(
        said(text.as_bytes()),
        Some(Said {
            name: "HSBC".to_owned(),
            at: Some(1_797_415_205_250),
        })
    );
}

#[test]
fn a_name_is_read_as_json_writes_it() {
    let text = r#"{"type":"custom-title","customTitle": "say \"hi\" \u00e4","sessionId":"1"}"#;
    let found = said(text.as_bytes()).expect("a name");
    assert_eq!(found.name, "say \"hi\" ä");
    assert_eq!(found.at, None);
}

#[test]
fn words_in_a_message_are_not_the_name() {
    // Inside a message the quotes are escaped, so the key does not stand there.
    let text = r#"{"type":"user","timestamp":"2026-12-16T10:00:00Z","message":{"content":"{\"customTitle\":\"NO\"}"}}"#;
    assert_eq!(said(text.as_bytes()), None);
    // Cut off in the middle of a name: no name.
    assert_eq!(said(br#"{"type":"custom-title","customTitle":"HS"#), None);
    assert_eq!(said(b""), None);
}

#[test]
fn what_another_machine_lists_is_read_the_same_way() {
    let text = concat!(
        "\"timestamp\":\"2026-12-16T10:00:00.000Z\"\n",
        "\"customTitle\":\"LINKS\"\n",
        "\"timestamp\":\"2026-12-16T11:00:00.000Z\"\n",
    );
    let found = said(text.as_bytes()).expect("a name");
    assert_eq!(found.name, "LINKS");
    assert_eq!(found.at, Some(1_797_418_800_000));
}

#[test]
fn the_newest_time_stands_for_a_name() {
    let found = newest([
        ("A".to_owned(), 5),
        ("B".to_owned(), 9),
        ("A".to_owned(), 7),
        ("A".to_owned(), 0),
        (String::new(), 99),
    ]);
    assert_eq!(found.len(), 2);
    assert_eq!(found["A"], 7);
    assert_eq!(found["B"], 9);
}

#[test]
fn conversations_are_found_by_the_name_in_their_file() {
    let home = tempfile::tempdir().expect("a folder");
    let project = home.path().join(".claude/projects/-a");
    std::fs::create_dir_all(&project).expect("a project");
    let line = |name: &str, time: &str| {
        format!(
            "{{\"type\":\"user\",\"timestamp\":\"{time}\"}}\n{{\"type\":\"custom-title\",\"customTitle\":\"{name}\"}}\n"
        )
    };
    std::fs::write(project.join("1.jsonl"), line("ONE", "2026-12-16T10:00:00Z")).expect("written");
    // The name stands far from the end: the long look finds it.
    let mut long = line("TWO", "2026-12-16T09:00:00Z");
    long.push_str(&"{\"type\":\"attachment\"}\n".repeat(20_000));
    std::fs::write(project.join("2.jsonl"), long).expect("written");
    std::fs::write(project.join("3.jsonl"), "{\"type\":\"user\"}\n").expect("written");
    std::fs::write(
        project.join("notes.txt"),
        line("NO", "2026-12-16T10:00:00Z"),
    )
    .expect("written");
    let mut found = saved(home.path());
    found.sort();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0], ("ONE".to_owned(), 1_797_415_200_000));
    assert_eq!(found[1].0, "TWO");
}

/// Against this Mac's own conversations: `cargo test -p warp --lib
/// the_conversations_of_this_mac -- --ignored --nocapture`.
#[test]
#[ignore]
fn the_conversations_of_this_mac() {
    let home = dirs::home_dir().expect("a home");
    let begun = Instant::now();
    let found = newest(saved(&home));
    println!("{} names in {:?}", found.len(), begun.elapsed());
    let mut found: Vec<_> = found.into_iter().collect();
    found.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
    for (name, at) in found.iter().take(8) {
        println!(
            "{name}: {}",
            DateTime::from_timestamp_millis(*at as i64).expect("a time")
        );
    }
    let begun = Instant::now();
    let again = saved(&home);
    println!("again: {} in {:?}", again.len(), begun.elapsed());
}
