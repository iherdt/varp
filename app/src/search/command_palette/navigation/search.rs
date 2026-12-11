use std::ops::Range;

use fuzzy_match::match_indices_case_insensitive;
use itertools::Itertools;
use warp_search_core::data_source::QueryResult;
use warp_search_core::mixer::SyncDataSource;
use warpui::{AppContext, ModelHandle};

use crate::pane_group::PaneId;
use crate::search::command_palette::navigation::DataSource;
use crate::search::command_palette::navigation::render::CommandRenderInfo;
use crate::search::command_palette::navigation::search_item::SearchItem;
use crate::session_management::{CommandContext, SessionNavigationData, SessionSource};

/// A session that was fuzzy matched against a search term.
pub struct MatchedSession {
    pub session: SessionNavigationData,
    pub match_result: SessionMatchResult,
}

impl MatchedSession {
    /// Returns the score for the [`MatchedSession`]. If there was no match result, a score of `0`
    /// is returned.
    pub fn score(&self) -> i64 {
        self.match_result.score
    }

    /// Returns the [`SessionHighlightIndices`] belonging to the matched session.
    pub fn highlight_indices(&self) -> &SessionHighlightIndices {
        &self.match_result.highlight_indices
    }
}

/// Result from matching a session.
#[derive(Debug)]
pub struct SessionMatchResult {
    score: i64,
    highlight_indices: SessionHighlightIndices,
}

impl SessionMatchResult {
    /// Returns a dummy match result when there is no match.
    pub fn no_match() -> Self {
        SessionMatchResult {
            score: 0,
            highlight_indices: SessionHighlightIndices {
                command_indices: None,
                hint_text_indices: vec![],
            },
        }
    }
}

/// Matching indices for a matched session.
#[derive(Debug)]
pub struct SessionHighlightIndices {
    pub(super) command_indices: Option<Vec<usize>>,
    pub(super) hint_text_indices: Vec<usize>,
}

impl SessionHighlightIndices {
    fn new(
        matched_indices: Vec<usize>,
        session_highlights: SearchableSessionStringRanges,
    ) -> SessionHighlightIndices {
        // Allow lazy evaluations here. Using `then_some` will eagerly compute these
        // values, which can lead to underflow.
        #[allow(clippy::unnecessary_lazy_evaluations)]
        let command_indices = session_highlights.command_range.map(|command_range| {
            matched_indices
                .iter()
                .filter(|&idx| command_range.contains(idx))
                .map(|idx| *idx - command_range.start)
                .collect::<Vec<usize>>()
        });

        #[allow(clippy::unnecessary_lazy_evaluations)]
        let hint_text_indices = matched_indices
            .iter()
            .filter(|&idx| session_highlights.hint_text_range.contains(idx))
            .map(|idx| *idx - session_highlights.hint_text_range.start)
            .collect::<Vec<usize>>();

        SessionHighlightIndices {
            command_indices,
            hint_text_indices,
        }
    }
}

/// Returns an iterator of sessions that match `search_term`.
pub fn filter_sessions<'a, 'b, I>(
    sessions_iter: I,
    search_term: &'b str,
) -> impl Iterator<Item = MatchedSession> + use<'a, 'b, I>
where
    I: IntoIterator<Item = &'a SessionNavigationData>,
{
    sessions_iter
        .into_iter()
        .filter_map(move |session| {
            if search_term.is_empty() {
                Some((SessionMatchResult::no_match(), session.clone()))
            } else {
                let (searchable_string, session_highlights) =
                    searchable_session_string_and_ranges(session);

                match_indices_case_insensitive(&searchable_string, search_term).map(|result| {
                    let highlight_indices =
                        SessionHighlightIndices::new(result.matched_indices, session_highlights);
                    (
                        SessionMatchResult {
                            score: result.score,
                            highlight_indices,
                        },
                        session.clone(),
                    )
                })
            }
        })
        .map(|(match_result, session)| MatchedSession {
            session,
            match_result,
        })
}

/// The searchable string format is: [prompt] [command] [hint text] [tab name] [pane name],
/// where [command] and the names may or may not be present.
///
/// The names come last so that the command and hint text ranges, which are the only
/// highlighted parts, stay where they are.
fn searchable_session_string_and_ranges(
    session: &SessionNavigationData,
) -> (String, SearchableSessionStringRanges) {
    let mut searchable_string = session.prompt().to_string();
    let prompt_end = session.prompt().chars().count();

    let command_range = match session.command_context() {
        CommandContext::LastRunCommand {
            last_run_command,
            mins_since_completion: _,
        } => {
            // Fuzzy search gives different weights to characters in the same word vs different words.
            searchable_string.push(' ');
            searchable_string.push_str(last_run_command.as_str());

            let start = prompt_end + 1;
            let end = start + last_run_command.chars().count();
            Some(start..end)
        }
        CommandContext::RunningCommand { running_command } => {
            // Fuzzy search gives different weights to characters in the same word vs different words.
            searchable_string.push(' ');
            searchable_string.push_str(running_command.as_str());

            let start = prompt_end + 1;
            let end = start + running_command.chars().count();
            Some(start..end)
        }
        CommandContext::LastRunAIBlock { prompt } | CommandContext::RunningAIBlock { prompt } => {
            // Fuzzy search gives different weights to characters in the same word vs different words.
            searchable_string.push(' ');
            searchable_string.push_str(prompt.as_str());

            let start = prompt_end + 1;
            let end = start + prompt.chars().count();
            Some(start..end)
        }
        CommandContext::None => None,
    };

    let command_info = CommandRenderInfo::from_context(session.command_context());
    searchable_string.push(' ');
    searchable_string.push_str(command_info.hint_text.as_str());
    let hint_text_range = match &command_range {
        Some(command_range) => {
            let start = command_range.end + 1;
            let end = start + command_info.hint_text.chars().count();
            start..end
        }
        None => {
            let start = prompt_end + 1;
            let end = start + command_info.hint_text.chars().count();
            start..end
        }
    };

    append_custom_names(&mut searchable_string, session.custom_names());

    (
        searchable_string,
        SearchableSessionStringRanges {
            command_range,
            hint_text_range,
        },
    )
}

/// Appends the custom tab and pane names of a session to its searchable string, so the
/// session can be found by the name the user gave it.
fn append_custom_names<'a>(
    searchable_string: &mut String,
    custom_names: impl Iterator<Item = &'a str>,
) {
    for name in custom_names {
        searchable_string.push(' ');
        searchable_string.push_str(name);
    }
}

struct SearchableSessionStringRanges {
    command_range: Option<Range<usize>>,
    hint_text_range: Range<usize>,
}

type SearcherAction = <DataSource as SyncDataSource>::Action;

pub trait SessionSearcher {
    fn search(
        &self,
        _search_term: &str,
        _app: &AppContext,
    ) -> anyhow::Result<Vec<QueryResult<SearcherAction>>>;

    fn active_session_id(&self, app: &AppContext) -> Option<PaneId>;
}

pub struct FuzzySessionSearcher {
    pub(crate) session_source_handle: ModelHandle<SessionSource>,
}

impl SessionSearcher for FuzzySessionSearcher {
    fn search(
        &self,
        search_term: &str,
        app: &AppContext,
    ) -> anyhow::Result<Vec<QueryResult<SearcherAction>>> {
        let active_session_id = match self.session_source_handle.as_ref(app) {
            SessionSource::None => None,
            SessionSource::Set { active_pane_id, .. } => Some(*active_pane_id),
        };

        // Sort sessions by last focus timestamp so sessions that were focused first are shown first.
        let all_sessions =
            SessionNavigationData::all_sessions(app).sorted_by_key(|x| x.last_focus_ts());

        Ok(filter_sessions(all_sessions.as_slice(), search_term)
            .map(|matched_session| SearchItem::new(matched_session, active_session_id).into())
            .collect())
    }

    fn active_session_id(&self, app: &AppContext) -> Option<PaneId> {
        match self.session_source_handle.as_ref(app) {
            SessionSource::None => None,
            SessionSource::Set { active_pane_id, .. } => Some(*active_pane_id),
        }
    }
}

#[cfg(not(target_family = "wasm"))]
pub use full_text_searcher::FullTextSessionSearcher;
#[cfg(not(target_family = "wasm"))]
mod full_text_searcher {
    use std::collections::{HashMap, HashSet};

    use fuzzy_match::match_indices_case_insensitive_ignore_spaces;
    use itertools::Itertools;
    use warp_search_core::data_source::QueryResult;
    use warp_search_core::define_search_schema;
    use warp_search_core::searcher::{DEFAULT_MEMORY_BUDGET, SCORE_CONVERSION_FACTOR};
    use warpui::{AppContext, ModelHandle};

    use crate::pane_group::PaneId;
    use crate::search::command_palette::navigation::search::{
        MatchedSession, SearcherAction, SessionHighlightIndices, SessionMatchResult,
        SessionSearcher, searchable_session_string_and_ranges,
    };
    use crate::search::command_palette::navigation::search_item::SearchItem;
    use crate::session_management::{SessionNavigationData, SessionSource};

    define_search_schema!(
        schema_name: SESSION_SEARCH_SCHEMA,
        config_name: SessionSearchConfig,
        search_doc: SessionSearchDocument,
        identifying_doc: SessionIdDocument,
        search_fields: [session: 1.0],
        id_fields: [search_id: u64],
    );

    pub struct FullTextSessionSearcher {
        pub(crate) session_source_handle: ModelHandle<SessionSource>,
    }

    impl SessionSearcher for FullTextSessionSearcher {
        fn search(
            &self,
            search_term: &str,
            app: &AppContext,
        ) -> anyhow::Result<Vec<QueryResult<SearcherAction>>> {
            let active_session_id = match self.session_source_handle.as_ref(app) {
                SessionSource::None => None,
                SessionSource::Set { active_pane_id, .. } => Some(*active_pane_id),
            };

            if search_term.is_empty() {
                return Ok(SessionNavigationData::all_sessions(app)
                    .sorted_by_key(|session| session.last_focus_ts())
                    .map(|session| {
                        let matched_session = MatchedSession {
                            session,
                            match_result: SessionMatchResult::no_match(),
                        };
                        SearchItem::new(matched_session, active_session_id).into()
                    })
                    .collect());
            }

            let mut sessions = Vec::new();
            let mut search_strings = Vec::new();
            let mut custom_names = Vec::new();
            for session in SessionNavigationData::all_sessions(app) {
                let (search_string, highlight) = searchable_session_string_and_ranges(&session);
                custom_names.push(session.custom_names().map(str::to_owned).collect_vec());
                search_strings.push(search_string);
                sessions.push(Some((session, highlight)));
            }

            Ok(
                search_session_strings_loosely(&search_strings, &custom_names, search_term)?
                    .into_iter()
                    .filter_map(|string_match| {
                        let (session, highlight) = sessions.get_mut(string_match.index)?.take()?;
                        let highlight_indices =
                            SessionHighlightIndices::new(string_match.char_indices, highlight);
                        let match_result = SessionMatchResult {
                            score: (string_match.score * SCORE_CONVERSION_FACTOR) as i64,
                            highlight_indices,
                        };
                        let matched_session = MatchedSession {
                            session,
                            match_result,
                        };
                        Some(SearchItem::new(matched_session, active_session_id).into())
                    })
                    .collect(),
            )
        }

        fn active_session_id(&self, app: &AppContext) -> Option<PaneId> {
            match self.session_source_handle.as_ref(app) {
                SessionSource::None => None,
                SessionSource::Set { active_pane_id, .. } => Some(*active_pane_id),
            }
        }
    }

    impl FullTextSessionSearcher {
        pub fn new(session_source_handle: ModelHandle<SessionSource>) -> Self {
            Self {
                session_source_handle,
            }
        }
    }

    /// A searchable session string that matched a search term.
    pub(super) struct SessionStringMatch {
        /// Position of the matched string in the slice that was searched.
        pub(super) index: usize,
        /// The relevance score from the full-text index.
        pub(super) score: f64,
        /// Char-based indices into the matched string to highlight.
        pub(super) char_indices: Vec<usize>,
    }

    /// Indexes `search_strings`, one per session, and returns those that match `search_term`.
    ///
    /// The session data source lowercases the query, and the index matches terms
    /// case-sensitively, so the strings are indexed in lowercase as well. Without this, a
    /// session whose command contains more than one uppercase letter (e.g. `cd MyProject`)
    /// can never be found.
    pub(super) fn search_session_strings(
        search_strings: &[String],
        search_term: &str,
    ) -> anyhow::Result<Vec<SessionStringMatch>> {
        let searcher = SESSION_SEARCH_SCHEMA.create_searcher(DEFAULT_MEMORY_BUDGET);

        let indexed_strings = search_strings
            .iter()
            .map(|search_string| lowercase_preserving_char_count(search_string))
            .collect_vec();
        searcher.build_index(indexed_strings.iter().enumerate().map(
            |(index, indexed_string)| SessionSearchDocument {
                session: indexed_string.clone(),
                search_id: index as u64,
            },
        ))?;

        Ok(searcher
            .search_id(search_term)?
            .into_iter()
            .filter_map(|search_match| {
                let index = search_match.values.search_id as usize;
                // Highlights are byte offsets into the indexed (lowercased) string. Its chars
                // line up one to one with the original string, so the resulting char indices
                // are valid for both.
                let char_indices = byte_indices_to_char_indices(
                    indexed_strings.get(index)?,
                    search_match.highlights.session,
                );
                Some(SessionStringMatch {
                    index,
                    score: search_match.score,
                    char_indices,
                })
            })
            .collect())
    }

    /// How a loose match ranks against the lowest-scoring full-text match: a session that
    /// contains the search term comes after every full-text match, and a session whose name
    /// only fuzzy-matches comes after those.
    const CONTAINS_SCORE_FACTOR: f64 = 0.5;
    const FUZZY_NAME_SCORE_FACTOR: f64 = 0.25;
    /// Fuzzy scores above this no longer improve the rank of a fuzzy name match.
    const FUZZY_NAME_SCORE_CAP: i64 = 1000;

    /// Searches `search_strings` like [`search_session_strings`], then adds the sessions that
    /// the full-text index misses but that match loosely:
    ///
    /// * the search term is contained in the session's string, in any case, also in the
    ///   middle of a word (`sheet` finds `PrepSheet`), or
    /// * the search term fuzzy-matches one of the session's custom names (`prsh` finds
    ///   `PrepSheet`).
    ///
    /// `custom_names` holds the custom tab and pane names of the session at the same index.
    pub(super) fn search_session_strings_loosely(
        search_strings: &[String],
        custom_names: &[Vec<String>],
        search_term: &str,
    ) -> anyhow::Result<Vec<SessionStringMatch>> {
        let mut matches = search_session_strings(search_strings, search_term)?;

        let lowest_score = matches
            .iter()
            .map(|string_match| string_match.score)
            .fold(f64::INFINITY, f64::min);
        let base_score = if lowest_score.is_finite() && lowest_score > 0.0 {
            lowest_score
        } else {
            1.0
        };
        let already_matched: HashSet<usize> = matches
            .iter()
            .map(|string_match| string_match.index)
            .collect();

        let search_term = search_term.to_lowercase();
        for (index, search_string) in search_strings.iter().enumerate() {
            if already_matched.contains(&index) {
                continue;
            }

            if let Some(char_indices) = contained_term_char_indices(search_string, &search_term) {
                matches.push(SessionStringMatch {
                    index,
                    score: base_score * CONTAINS_SCORE_FACTOR,
                    char_indices,
                });
                continue;
            }

            let names = custom_names.get(index).map(Vec::as_slice).unwrap_or(&[]);
            if let Some(fuzzy_score) = best_fuzzy_name_score(names, &search_term) {
                // A better fuzzy match ranks higher, but always below a session that contains
                // the term.
                let quality = fuzzy_score.clamp(0, FUZZY_NAME_SCORE_CAP - 1) as f64
                    / FUZZY_NAME_SCORE_CAP as f64;
                matches.push(SessionStringMatch {
                    index,
                    score: base_score * FUZZY_NAME_SCORE_FACTOR * (1.0 + quality),
                    // Names are not highlighted in the result row.
                    char_indices: Vec::new(),
                });
            }
        }

        Ok(matches)
    }

    /// Returns the char indices to highlight if every word of `search_term` is contained in
    /// `search_string`, ignoring case. `search_term` must be lowercase.
    fn contained_term_char_indices(search_string: &str, search_term: &str) -> Option<Vec<usize>> {
        let lowercased = lowercase_preserving_char_count(search_string);

        let mut char_indices = Vec::new();
        let mut words = search_term.split_whitespace().peekable();
        words.peek()?;
        for word in words {
            let byte_start = lowercased.find(word)?;
            let char_start = lowercased[..byte_start].chars().count();
            char_indices.extend(char_start..char_start + word.chars().count());
        }
        char_indices.sort_unstable();
        char_indices.dedup();
        Some(char_indices)
    }

    /// Returns the best fuzzy score of `search_term` against any of `names`, if one matches.
    fn best_fuzzy_name_score(names: &[String], search_term: &str) -> Option<i64> {
        names
            .iter()
            .filter_map(|name| match_indices_case_insensitive_ignore_spaces(name, search_term))
            .map(|fuzzy_match| fuzzy_match.score)
            .max()
    }

    /// Lowercases `text` one char at a time. A char whose lowercase form is more than one
    /// char (e.g. `İ`) is kept as is, so that char indices into the result are also valid
    /// char indices into `text`.
    pub(super) fn lowercase_preserving_char_count(text: &str) -> String {
        text.chars()
            .map(|c| {
                let mut lowercase = c.to_lowercase();
                match (lowercase.next(), lowercase.next()) {
                    (Some(lowercase_char), None) => lowercase_char,
                    _ => c,
                }
            })
            .collect()
    }

    /// Converts byte-based indices (from Tantivy snippet highlighting) into
    /// char-based indices that align with the char-based ranges used by
    /// [`SessionHighlightIndices`].
    pub(super) fn byte_indices_to_char_indices(text: &str, byte_indices: Vec<usize>) -> Vec<usize> {
        let byte_to_char: HashMap<usize, usize> = text
            .char_indices()
            .enumerate()
            .map(|(char_idx, (byte_idx, _))| (byte_idx, char_idx))
            .collect();

        byte_indices
            .into_iter()
            .filter_map(|byte_idx| byte_to_char.get(&byte_idx).copied())
            .collect()
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "search_tests.rs"]
mod tests;
