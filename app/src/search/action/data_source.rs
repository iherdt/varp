use std::collections::HashMap;
use std::sync::Arc;

use fuzzy_match::{FuzzyMatchResult, match_indices_case_insensitive};
use warp_search_core::data_source::{DataSourceSearchError, Query, QueryResult};
use warp_search_core::mixer::{DataSourceRunErrorWrapper, SyncDataSource};
use warpui::keymap::{BindingId, DescriptionContext};
use warpui::{AppContext, Entity, ModelContext, ModelHandle};

use crate::search::action::search_item::MatchedBinding;
use crate::search::binding_source::BindingSource;
use crate::search::command_palette::mixer::CommandPaletteItemAction;
use crate::util::bindings::CommandBinding;

/// Data source for [`CommandBinding`]s. Produces a list of in-app actions a user can currently
/// perform.
pub struct CommandBindingDataSource {
    searcher: Box<dyn ActionSearcher>,
}

impl CommandBindingDataSource {
    #[cfg(not(target_family = "wasm"))]
    pub fn new(binding_source: ModelHandle<BindingSource>, ctx: &mut ModelContext<Self>) -> Self {
        if warp_features::FeatureFlag::UseTantivySearch.is_enabled() {
            Self::new_full_text(binding_source, ctx)
        } else {
            Self::new_fuzzy(binding_source, ctx)
        }
    }

    #[cfg(target_family = "wasm")]
    pub fn new(binding_source: ModelHandle<BindingSource>, ctx: &mut ModelContext<Self>) -> Self {
        Self::new_fuzzy(binding_source, ctx)
    }

    #[cfg(not(target_family = "wasm"))]
    fn new_full_text(
        binding_source: ModelHandle<BindingSource>,
        ctx: &mut ModelContext<Self>,
    ) -> Self {
        ctx.observe(&binding_source, Self::on_binding_source_changed);

        let searcher = Box::new(full_text_searcher::FullTextActionSearcher::new());
        Self { searcher }
    }

    fn new_fuzzy(binding_source: ModelHandle<BindingSource>, ctx: &mut ModelContext<Self>) -> Self {
        ctx.observe(&binding_source, Self::on_binding_source_changed);

        let searcher = Box::new(FuzzyActionSearcher {
            all_bindings: Default::default(),
        });
        Self { searcher }
    }

    /// Returns a [`QueryResult`] for a binding with `binding_id`. `None` if no result was found
    /// with the given ID.
    pub fn query_result(
        &self,
        binding_id: BindingId,
    ) -> Option<QueryResult<CommandPaletteItemAction>> {
        self.searcher.bindings().get(&binding_id).map(|binding| {
            MatchedBinding::new(FuzzyMatchResult::no_match(), binding.clone()).into()
        })
    }

    fn on_binding_source_changed(
        &mut self,
        source: ModelHandle<BindingSource>,
        ctx: &mut ModelContext<Self>,
    ) {
        let (window_id, view_id, binding_filter_fn) = match source.as_ref(ctx) {
            BindingSource::None => return,
            BindingSource::View {
                window_id,
                view_id,
                binding_filter_fn,
            } => (*window_id, *view_id, binding_filter_fn.clone()),
        };

        *self.searcher.bindings_mut() = ctx
            .key_bindings_for_view(window_id, view_id)
            .into_iter()
            .filter_map(|lens| CommandBinding::from_lens(lens, ctx))
            .filter(|binding| binding_filter_fn.as_ref().is_none_or(|f| f(binding)))
            .filter(|binding| {
                warp_core::channel::ChannelState::has_warp_server()
                    || !needs_warp_server(&binding.name)
            })
            .map(Arc::new)
            .map(|binding| (binding.id, binding))
            .collect();

        self.searcher.build_index();
        ctx.emit(Event::IndexUpdated);
    }
}

impl SyncDataSource for CommandBindingDataSource {
    type Action = CommandPaletteItemAction;

    fn run_query(
        &self,
        query: &Query,
        _app: &AppContext,
    ) -> Result<Vec<QueryResult<Self::Action>>, DataSourceRunErrorWrapper> {
        self.searcher
            .search(&query.text.trim().to_lowercase())
            .map_err(|err| {
                let search_error = DataSourceSearchError::new(err.to_string());
                Box::new(search_error) as DataSourceRunErrorWrapper
            })
    }
}

/// Varp: commands for Warp's account, AI, Drive, sharing and links, which a
/// build without Warp's servers cannot carry out.
/// Actions that only work with Warp's servers (cloud agents, Drive, sharing,
/// the account, Oz): left out of the palette and the keyboard shortcuts
/// without them.
pub(crate) fn needs_warp_server(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "ai_assistant_panel:",
        "terminal:agent_onboarding_flow_",
        "terminal:ask_ai_assistant",
        "workspace:create_personal_",
        "workspace:create_team_",
        "workspace:import_to_",
        "workspace:link_to_",
    ];
    const NAMES: &[&str] = &[
        "/cloud-agent",
        "/manage-billing",
        "/team",
        "/upgrade",
        "input:clear_and_reset_ai_context_menu_query",
        "input:toggle_natural_language_command_search",
        "pane:share_pane_contents",
        "terminal:cycle_next_orchestration_child_agent",
        "terminal:cycle_previous_orchestration_child_agent",
        "terminal:generate_codebase_index",
        "terminal:jump_to_latest_agent_message",
        "terminal:load_agent_mode_conversation",
        "terminal:open_share_block_modal",
        "terminal:share_current_session",
        "terminal:stop_sharing_current_session",
        "terminal:toggle_conversation_details_panel",
        "terminal:toggle_teams_modal",
        "workspace:check_for_updates",
        "workspace:copy_access_token_to_clipboard",
        "workspace:export_all_warp_drive_objects",
        "workspace:init_project_rules",
        // The Oz command (Warp's cloud agents from the shell).
        "workspace:install_cli",
        "workspace:uninstall_cli",
        "workspace:left_panel_warp_drive",
        "workspace:log_out",
        "workspace:new_ambient_agent_tab",
        "workspace:open_agent_cli_launch_modal",
        "workspace:open_ai_fact_collection",
        "workspace:open_auto_handoff_sleep_modal",
        "workspace:open_build_plan_migration_modal",
        "workspace:open_chatgpt_plan_modal",
        "workspace:open_free_ai_removal_modal",
        "workspace:open_mcp_servers",
        "workspace:open_openwarp_launch_modal",
        "workspace:open_orchestration_launch_modal",
        "workspace:open_oz_launch_modal",
        "workspace:search_drive",
        "workspace:send_feedback",
        "workspace:show_ai_settings_page",
        "workspace:show_hoa_onboarding_flow",
        "workspace:show_mcp_servers_settings_page",
        "workspace:show_settings_account_page",
        "workspace:show_settings_billing_and_usage_page",
        "workspace:show_settings_environments_page",
        "workspace:show_settings_shared_blocks_page",
        "workspace:show_settings_teams_page",
        "workspace:toggle_agent_management_view",
        "workspace:toggle_ai_assistant",
        "workspace:toggle_resource_center",
        "workspace:toggle_warp_drive",
        "workspace:trigger_auto_handoff_to_cloud",
        "workspace:update_and_relaunch",
        "workspace:view_changelog",
        "workspace:write_codebase_index",
    ];
    PREFIXES.iter().any(|prefix| name.starts_with(prefix)) || NAMES.contains(&name)
}

pub enum Event {
    IndexUpdated,
}

impl Entity for CommandBindingDataSource {
    type Event = Event;
}

type SearcherAction = <CommandBindingDataSource as SyncDataSource>::Action;

trait ActionSearcher {
    fn search(&self, _search_term: &str) -> anyhow::Result<Vec<QueryResult<SearcherAction>>>;

    fn build_index(&mut self);

    /// Set of cached bindings, keyed on [`BindingId`]. This is cached via the [`BindingSource`]
    /// model to ensure that we surface bindings to the user that were executable _before_ the
    /// command palette was opened.
    fn bindings(&self) -> &HashMap<BindingId, Arc<CommandBinding>>;

    fn bindings_mut(&mut self) -> &mut HashMap<BindingId, Arc<CommandBinding>>;
}

struct FuzzyActionSearcher {
    all_bindings: HashMap<BindingId, Arc<CommandBinding>>,
}

impl ActionSearcher for FuzzyActionSearcher {
    fn search(&self, search_term: &str) -> anyhow::Result<Vec<QueryResult<SearcherAction>>> {
        Ok(self
            .all_bindings
            .values()
            .filter_map(move |binding| {
                if is_excluded_binding(binding) {
                    return None;
                }

                // Binding descriptions are almost always upper case. If a user searches with
                // lowercase text, the fuzzy matcher will weight this match lower because the case
                // between the search term and the description differ. As a result, we lowercase
                // both the search term and the description to ensure that we are matching the two
                // with the same casing.
                match_indices_case_insensitive(
                    binding
                        .description
                        .in_context(DescriptionContext::Default)
                        .to_lowercase()
                        .as_str(),
                    search_term.to_lowercase().as_str(),
                )
                .map(|result| (result, binding))
            })
            .map(|(match_result, binding)| {
                MatchedBinding::new(match_result, binding.clone()).into()
            })
            .collect())
    }

    fn build_index(&mut self) {}

    fn bindings(&self) -> &HashMap<BindingId, Arc<CommandBinding>> {
        &self.all_bindings
    }

    fn bindings_mut(&mut self) -> &mut HashMap<BindingId, Arc<CommandBinding>> {
        &mut self.all_bindings
    }
}

#[cfg(not(target_family = "wasm"))]
mod full_text_searcher {
    use std::collections::HashMap;
    use std::sync::Arc;

    use fuzzy_match::FuzzyMatchResult;
    use warp_search_core::data_source::QueryResult;
    use warp_search_core::define_search_schema;
    use warp_search_core::searcher::{
        DEFAULT_MEMORY_BUDGET, SCORE_CONVERSION_FACTOR, SimpleFullTextSearcher,
    };
    use warpui::keymap::{BindingId, DescriptionContext};

    use crate::search::action::data_source::{ActionSearcher, SearcherAction, is_excluded_binding};
    use crate::search::action::search_item::MatchedBinding;
    use crate::util::bindings::CommandBinding;

    define_search_schema!(
        schema_name: ACTION_SEARCH_SCHEMA,
        config_name: ActionSearchConfig,
        search_doc: ActionDocument,
        identifying_doc: ActionIdDocument,
        search_fields: [action: 1.0],
        id_fields: [id: u64]
    );

    pub(crate) struct FullTextActionSearcher {
        searcher: SimpleFullTextSearcher<ActionSearchConfig>,
        all_bindings: HashMap<BindingId, Arc<CommandBinding>>,
    }

    impl ActionSearcher for FullTextActionSearcher {
        fn search(&self, search_term: &str) -> anyhow::Result<Vec<QueryResult<SearcherAction>>> {
            // If the search term is empty, return all bindings (except excluded ones)
            if search_term.is_empty() {
                return Ok(self
                    .all_bindings
                    .values()
                    .filter_map(|binding| {
                        if is_excluded_binding(binding) {
                            return None;
                        }
                        let matched_binding =
                            MatchedBinding::new(FuzzyMatchResult::no_match(), binding.clone());
                        Some(QueryResult::from(matched_binding))
                    })
                    .collect());
            }

            // Execute the full-text search
            let matched_bindings = self.searcher.search_id(search_term)?;
            Ok(matched_bindings
                .into_iter()
                .filter_map(|match_result| {
                    let binding = self
                        .all_bindings
                        .get(&BindingId(match_result.values.id as usize))?;

                    if is_excluded_binding(binding) {
                        return None;
                    }

                    let matched_indices = match_result.highlights.action;
                    Some(
                        MatchedBinding::new(
                            FuzzyMatchResult {
                                score: (match_result.score * SCORE_CONVERSION_FACTOR) as i64,
                                matched_indices,
                            },
                            binding.clone(),
                        )
                        .into(),
                    )
                })
                .collect())
        }

        fn build_index(&mut self) {
            if self.rebuild_search_index().is_err() {
                warp_errors::report_error!("Failed to create search index writer for actions");
                self.clear_search_index();
            }
        }

        fn bindings(&self) -> &HashMap<BindingId, Arc<CommandBinding>> {
            &self.all_bindings
        }
        fn bindings_mut(&mut self) -> &mut HashMap<BindingId, Arc<CommandBinding>> {
            &mut self.all_bindings
        }
    }

    impl FullTextActionSearcher {
        pub(crate) fn new() -> Self {
            Self {
                searcher: ACTION_SEARCH_SCHEMA.create_searcher(DEFAULT_MEMORY_BUDGET),
                all_bindings: Default::default(),
            }
        }

        fn rebuild_search_index(&mut self) -> Result<(), anyhow::Error> {
            self.clear_search_index();
            let documents = self.all_bindings.iter().map(|(id, binding)| {
                let binding_description = binding
                    .description
                    .in_context(DescriptionContext::Default)
                    .to_lowercase();

                ActionDocument {
                    action: binding_description,
                    id: id.0 as u64,
                }
            });
            self.searcher.build_index(documents)
        }

        fn clear_search_index(&mut self) {
            if self.searcher.clear_search_index().is_err() {
                // As a workaround, we can create a new index and replace the old one.
                self.searcher = ACTION_SEARCH_SCHEMA.create_searcher(DEFAULT_MEMORY_BUDGET);
            }
        }
    }
}

// Context on why the search_drive action is excluded can be seen here: https://github.com/warpdotdev/warp-internal/pull/11705
fn is_excluded_binding(binding: &CommandBinding) -> bool {
    binding.name == *"workspace:search_drive"
}
