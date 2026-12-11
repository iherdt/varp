use super::full_text_searcher::{
    byte_indices_to_char_indices, lowercase_preserving_char_count, search_session_strings,
    search_session_strings_loosely,
};
use super::{SearchableSessionStringRanges, SessionHighlightIndices, append_custom_names};

// ── byte_indices_to_char_indices ─────────────────────────────────────

#[test]
fn ascii_only_is_identity() {
    let text = "hello world";
    assert_eq!(
        byte_indices_to_char_indices(text, vec![0, 6, 10]),
        vec![0, 6, 10]
    );
}

#[test]
fn multi_byte_chars_shift_indices() {
    // '→' is 3 bytes.  Layout:
    //   byte 0..3  = '→'  (char 0)
    //   byte 3     = ' '  (char 1)
    //   byte 4     = 'l'  (char 2)
    //   byte 5     = 's'  (char 3)
    let text = "→ ls";
    assert_eq!(
        byte_indices_to_char_indices(text, vec![0, 3, 4, 5]),
        vec![0, 1, 2, 3]
    );
}

#[test]
fn continuation_bytes_are_filtered_out() {
    // '→' occupies bytes 0, 1, 2.  Only byte 0 is a char boundary.
    let text = "→ls";
    assert_eq!(
        byte_indices_to_char_indices(text, vec![0, 1, 2, 3, 4]),
        vec![0, 1, 2] // char 0='→', char 1='l', char 2='s'
    );
}

#[test]
fn empty_inputs() {
    assert_eq!(
        byte_indices_to_char_indices("", vec![]),
        Vec::<usize>::new()
    );
    assert_eq!(
        byte_indices_to_char_indices("abc", vec![]),
        Vec::<usize>::new()
    );
}

#[test]
fn mixed_width_characters() {
    // 'é' is 2 bytes, '→' is 3 bytes, 'a' is 1 byte.
    // Layout: é(0..2) →(2..5) a(5)
    let text = "é→a";
    assert_eq!(
        byte_indices_to_char_indices(text, vec![0, 2, 5]),
        vec![0, 1, 2] // char 0='é', char 1='→', char 2='a'
    );
}

#[test]
fn out_of_bounds_byte_indices_are_dropped() {
    let text = "ab";
    assert_eq!(
        byte_indices_to_char_indices(text, vec![0, 1, 99]),
        vec![0, 1]
    );
}

// ── End-to-end: highlight pipeline with multi-byte prompt ────────────

/// Simulates the same range construction that `searchable_session_string_and_ranges`
/// performs, then verifies that char-converted Tantivy byte indices produce
/// correct per-element highlights.
#[test]
fn highlight_indices_correct_after_byte_to_char_conversion() {
    // Prompt with multi-byte chars: "→⇒≠" = 3 chars, 9 bytes.
    let prompt = "→⇒≠";
    let command = "ls";
    let hint = "Running...";

    // Build the searchable string the same way the production code does.
    let mut searchable = prompt.to_string();
    let prompt_end = prompt.chars().count(); // 3

    searchable.push(' ');
    searchable.push_str(command);
    let cmd_start = prompt_end + 1; // 4
    let cmd_end = cmd_start + command.chars().count(); // 6
    let command_range = Some(cmd_start..cmd_end);

    searchable.push(' ');
    searchable.push_str(hint);
    let hint_start = cmd_end + 1; // 7
    let hint_end = hint_start + hint.chars().count(); // 17
    let hint_text_range = hint_start..hint_end;

    // Simulate Tantivy returning byte offsets for "ls" in the searchable
    // string.  "→⇒≠ ls Running..." — 'l' is at byte 10, 's' at byte 11.
    let byte_of_l = searchable.find('l').unwrap();
    let byte_of_s = byte_of_l + 1;
    assert_eq!(byte_of_l, 10, "precondition: 'l' should be at byte 10");

    // Without conversion these byte offsets (10, 11) would NOT fall in the
    // char-based command_range (4..6), so highlights would be lost.
    let char_indices = byte_indices_to_char_indices(&searchable, vec![byte_of_l, byte_of_s]);

    let ranges = SearchableSessionStringRanges {
        command_range,
        hint_text_range,
    };
    let highlights = SessionHighlightIndices::new(char_indices, ranges);

    // 'l' and 's' should map to command-relative indices 0 and 1.
    assert_eq!(highlights.command_indices, Some(vec![0, 1]));
    assert!(highlights.hint_text_indices.is_empty());
}

/// Same scenario but without the conversion — demonstrates the bug.
#[test]
fn raw_byte_indices_produce_wrong_highlights() {
    let prompt = "→⇒≠";
    let command = "ls";
    let hint = "Running...";

    let mut searchable = prompt.to_string();
    let prompt_end = prompt.chars().count(); // 3

    searchable.push(' ');
    searchable.push_str(command);
    let cmd_start = prompt_end + 1;
    let cmd_end = cmd_start + command.chars().count();
    let command_range = Some(cmd_start..cmd_end);

    searchable.push(' ');
    searchable.push_str(hint);
    let hint_start = cmd_end + 1;
    let hint_end = hint_start + hint.chars().count();
    let hint_text_range = hint_start..hint_end;

    // Feed raw byte offsets (10, 11) directly — the bug path.
    let byte_of_l = searchable.find('l').unwrap(); // 10
    let byte_of_s = byte_of_l + 1; // 11

    let ranges = SearchableSessionStringRanges {
        command_range,
        hint_text_range,
    };
    let highlights = SessionHighlightIndices::new(vec![byte_of_l, byte_of_s], ranges);

    // Byte 10 and 11 fall in the char-based hint_text_range (7..17), NOT the
    // command_range (4..6), so command highlights are lost and hint highlights
    // land on wrong characters.
    assert_eq!(highlights.command_indices, Some(vec![]));
    assert_eq!(highlights.hint_text_indices, vec![3, 4]); // wrong!
}

// ── Case-insensitive session search ──────────────────────────────────
//
// The session data source lowercases the query before it reaches the searcher, so these
// tests search for lowercase terms, as it does.

#[test]
fn session_with_mixed_case_command_is_found() {
    let search_strings = vec![
        "~/code main cd MyProject Completed 2 minutes ago".to_string(),
        "~/code main ls Running...".to_string(),
    ];

    let matches = search_session_strings(&search_strings, "myproject").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].index, 0);
}

#[test]
fn session_with_uppercase_command_is_found() {
    let search_strings = vec![
        "~/code main ls Running...".to_string(),
        "~/code main make DEPLOY Running...".to_string(),
    ];

    let matches = search_session_strings(&search_strings, "deploy").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].index, 1);
}

#[test]
fn highlights_point_at_the_original_mixed_case_string() {
    // Multi-byte prompt, so byte offsets and char indices differ.
    let search_string = "→⇒≠ cd MyProject Running...".to_string();
    let command_start = search_string
        .chars()
        .position(|c| c == 'M')
        .expect("precondition: the string contains 'M'");

    let matches =
        search_session_strings(std::slice::from_ref(&search_string), "myproject").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(
        matches[0].char_indices,
        (command_start..command_start + "MyProject".chars().count()).collect::<Vec<_>>()
    );
}

#[test]
fn lowercasing_keeps_char_positions() {
    assert_eq!(
        lowercase_preserving_char_count("cd MyProject"),
        "cd myproject"
    );

    // 'İ' lowercases to two chars ("i̇"), which would shift every later char index, so it is
    // kept as is.
    let text = "İstanbul README";
    let lowercased = lowercase_preserving_char_count(text);
    assert_eq!(lowercased, "İstanbul readme");
    assert_eq!(lowercased.chars().count(), text.chars().count());
}

// ── Custom tab and pane names ────────────────────────────────────────

#[test]
fn custom_names_are_appended_after_the_hint_text() {
    let mut search_string = "~ Completed just now".to_string();

    append_custom_names(&mut search_string, ["PrepSheet", "logs"].into_iter());

    assert_eq!(search_string, "~ Completed just now PrepSheet logs");
}

#[test]
fn no_custom_names_leaves_the_string_unchanged() {
    let mut search_string = "~ Completed just now".to_string();

    append_custom_names(&mut search_string, std::iter::empty());

    assert_eq!(search_string, "~ Completed just now");
}

#[test]
fn session_is_found_by_its_tab_name() {
    // Two idle sessions in the same directory that differ only in their tab name.
    let mut renamed = "~ Completed just now".to_string();
    append_custom_names(&mut renamed, std::iter::once("PrepSheet"));
    let search_strings = vec!["~ Completed just now".to_string(), renamed];

    let matches = search_session_strings(&search_strings, "prepsheet").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].index, 1);
}

#[test]
fn tab_name_match_does_not_highlight_the_command_or_hint_text() {
    let prompt = "~";
    let command = "ls";
    let hint_text = "Completed just now";
    let mut search_string = format!("{prompt} {command} {hint_text}");
    append_custom_names(&mut search_string, std::iter::once("PrepSheet"));

    let prompt_end = prompt.chars().count();
    let command_start = prompt_end + 1;
    let command_end = command_start + command.chars().count();
    let hint_start = command_end + 1;
    let hint_end = hint_start + hint_text.chars().count();

    let matches =
        search_session_strings(std::slice::from_ref(&search_string), "prepsheet").unwrap();
    assert_eq!(matches.len(), 1);

    let highlight_indices = SessionHighlightIndices::new(
        matches
            .into_iter()
            .next()
            .expect("checked above")
            .char_indices,
        SearchableSessionStringRanges {
            command_range: Some(command_start..command_end),
            hint_text_range: hint_start..hint_end,
        },
    );

    assert_eq!(highlight_indices.command_indices, Some(vec![]));
    assert!(highlight_indices.hint_text_indices.is_empty());
}

// ── Loose matching: contains and fuzzy names ─────────────────────────

/// Builds the inputs of `search_session_strings_loosely` for idle sessions in `~` that
/// differ only in their tab name.
fn sessions_named(names: &[Option<&str>]) -> (Vec<String>, Vec<Vec<String>>) {
    names
        .iter()
        .map(|name| {
            let mut search_string = "~ Completed just now".to_string();
            append_custom_names(&mut search_string, name.iter().copied());
            let custom_names = name.iter().map(|name| name.to_string()).collect();
            (search_string, custom_names)
        })
        .unzip()
}

fn loosely_matched_indices(
    search_strings: &[String],
    custom_names: &[Vec<String>],
    search_term: &str,
) -> Vec<usize> {
    let mut matches =
        search_session_strings_loosely(search_strings, custom_names, search_term).unwrap();
    // Best match first.
    matches.sort_by(|a, b| b.score.total_cmp(&a.score));
    matches
        .into_iter()
        .map(|string_match| string_match.index)
        .collect()
}

#[test]
fn name_is_found_by_a_part_in_the_middle() {
    let (search_strings, custom_names) = sessions_named(&[None, Some("PrepSheet")]);

    // Neither is a whole word or a prefix of one, so the full-text index finds nothing.
    assert!(
        search_session_strings(&search_strings, "sheet")
            .unwrap()
            .is_empty()
    );

    for search_term in ["sheet", "epsh", "SHEET", "pSheet"] {
        assert_eq!(
            loosely_matched_indices(&search_strings, &custom_names, search_term),
            vec![1],
            "search term: {search_term}"
        );
    }
}

#[test]
fn command_is_found_by_a_part_in_the_middle() {
    let search_strings = vec![
        "~ cr PrepSheet Running...".to_string(),
        "~ ls Completed just now".to_string(),
    ];
    let custom_names = vec![vec![], vec![]];

    let matches = search_session_strings_loosely(&search_strings, &custom_names, "sheet").unwrap();

    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].index, 0);
    // "Sheet" starts at char 9 of the string.
    assert_eq!(matches[0].char_indices, (9..14).collect::<Vec<_>>());
}

#[test]
fn name_is_found_by_a_fuzzy_match() {
    let (search_strings, custom_names) =
        sessions_named(&[None, Some("PrepSheet"), Some("billing")]);

    for search_term in ["prsh", "ppsheet", "prep sheet", "PSH"] {
        assert_eq!(
            loosely_matched_indices(&search_strings, &custom_names, search_term),
            vec![1],
            "search term: {search_term}"
        );
    }
}

#[test]
fn fuzzy_matching_only_applies_to_names() {
    // "cnw" is a subsequence of "Completed just now", which every session has.
    let (search_strings, custom_names) = sessions_named(&[None, Some("PrepSheet")]);

    assert!(loosely_matched_indices(&search_strings, &custom_names, "cnw").is_empty());
}

#[test]
fn whole_word_matches_rank_before_contained_and_fuzzy_matches() {
    let (search_strings, custom_names) = sessions_named(&[
        Some("ShipPrep"),     // contains "prep" at the end of a word
        Some("PrepSheet"),    // prefix of a word: found by the full-text index
        Some("MealPrepping"), // contains "prep" in the middle of a word
        Some("prep"),         // the whole word
        None,
    ]);

    let indices = loosely_matched_indices(&search_strings, &custom_names, "prep");

    // Every named session is found, the unnamed one is not.
    assert_eq!(indices.len(), 4);
    assert!(!indices.contains(&4));
    // Full-text matches (whole word, prefix) come before the contained match.
    let position = |index: usize| indices.iter().position(|i| *i == index).unwrap();
    assert!(position(3) < position(2));
    assert!(position(1) < position(2));
}

#[test]
fn every_word_of_the_term_must_be_contained() {
    let (search_strings, custom_names) = sessions_named(&[Some("PrepSheet"), Some("SheetMusic")]);

    assert_eq!(
        loosely_matched_indices(&search_strings, &custom_names, "sheet rep"),
        vec![0]
    );
}
