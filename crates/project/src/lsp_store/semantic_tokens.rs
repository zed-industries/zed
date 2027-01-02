use std::{ops::Range, slice::ChunksExact, sync::Arc};

use anyhow::Result;

use clock::Global;
use collections::{HashMap, HashSet};
use futures::{
    FutureExt as _,
    future::{Shared, join_all},
};
use gpui::{App, AppContext, AsyncApp, Context, Entity, ReadGlobal as _, SharedString, Task};
use language::{Buffer, LanguageName, language_settings::all_language_settings};
use lsp::LanguageServerId;
use rpc::{TypedEnvelope, proto};
use settings::{
    DefaultSemanticTokenRules, SemanticTokenRule, SemanticTokenRules, Settings as _, SettingsStore,
};
use smol::future::yield_now;

use text::{Anchor, Bias, LineEnding, OffsetUtf16, Point, PointUtf16, Unclipped};
use util::ResultExt as _;

use crate::{
    LanguageServerToQuery, LspStore, LspStoreEvent,
    lsp_command::{
        LspCommand, SemanticTokensDelta, SemanticTokensEdit, SemanticTokensFull,
        SemanticTokensResponse,
    },
    lsp_store::{
        DocumentSelectorPath, LanguageServerState, document_selector_context_for_language,
        document_selector_matches, missing_servers_to_query,
    },
    project_settings::ProjectSettings,
};

type StylizerKey = (LanguageServerId, Option<LanguageName>);

pub(super) struct SemanticTokenConfig {
    stylizers: HashMap<StylizerKey, (lsp::SemanticTokensLegend, SemanticTokenStylizer)>,
    rules: SemanticTokenRules,
    global_mode: settings::SemanticTokens,
}

impl SemanticTokenConfig {
    pub(super) fn new(cx: &App) -> Self {
        Self {
            stylizers: HashMap::default(),
            rules: ProjectSettings::get_global(cx)
                .global_lsp_settings
                .semantic_token_rules
                .clone(),
            global_mode: all_language_settings(None, cx).defaults.semantic_tokens,
        }
    }

    pub(super) fn remove_server_data(&mut self, server_id: LanguageServerId) {
        self.stylizers.retain(|&(id, _), _| id != server_id);
    }

    pub(super) fn update_rules(&mut self, new_rules: SemanticTokenRules) -> bool {
        if new_rules != self.rules {
            self.rules = new_rules;
            self.stylizers.clear();
            true
        } else {
            false
        }
    }

    /// Clears all cached stylizers.
    ///
    /// This is called when settings change to ensure that any modifications to
    /// language-specific semantic token rules (e.g. from extension install/uninstall)
    /// are picked up. Stylizers are recreated lazily on next use.
    pub(super) fn clear_stylizers(&mut self) {
        self.stylizers.clear();
    }

    pub(super) fn update_global_mode(&mut self, new_mode: settings::SemanticTokens) -> bool {
        if new_mode != self.global_mode {
            self.global_mode = new_mode;
            true
        } else {
            false
        }
    }
}

impl LspStore {
    pub fn semantic_tokens(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> SemanticTokensTask {
        let version_queried_for = buffer.read(cx).version();
        let capability_probe = SemanticTokensFull { for_server: None };
        let current_servers = self.language_server_ids_for_request(&buffer, &capability_probe, cx);
        let empty_current_servers_are_authoritative = self.as_local().is_some();
        let latest_lsp_data = self.latest_lsp_data(&buffer, cx);
        let semantic_tokens_data = latest_lsp_data.semantic_tokens.get_or_insert_default();
        let pending_refreshes = std::mem::take(&mut semantic_tokens_data.pending_refreshes);
        let current_servers_are_authoritative =
            !current_servers.is_empty() || empty_current_servers_are_authoritative;
        let server_set_shrank = current_servers_are_authoritative
            && (semantic_tokens_data
                .raw_tokens
                .servers
                .keys()
                .any(|server_id| !current_servers.contains(server_id))
                || semantic_tokens_data
                    .fetched_servers
                    .iter()
                    .any(|server_id| !current_servers.contains(server_id)));
        let cache_invalidated = !pending_refreshes.is_empty() || server_set_shrank;
        if cache_invalidated {
            semantic_tokens_data.update = None;
            semantic_tokens_data.generation += 1;
        }
        for refreshed_server in &pending_refreshes {
            semantic_tokens_data
                .raw_tokens
                .servers
                .remove(refreshed_server);
            semantic_tokens_data
                .fetched_servers
                .remove(refreshed_server);
        }
        let refreshed_servers = pending_refreshes
            .into_iter()
            .filter(|server_id| current_servers.contains(server_id))
            .collect::<HashSet<_>>();
        let missing_servers = if current_servers.is_empty() && current_servers_are_authoritative {
            semantic_tokens_data.raw_tokens.servers.clear();
            semantic_tokens_data.fetched_servers.clear();
            HashSet::default()
        } else {
            missing_servers_to_query(
                &mut semantic_tokens_data.raw_tokens.servers,
                &mut semantic_tokens_data.fetched_servers,
                &current_servers,
            )
            .unwrap_or_default()
        };
        if !missing_servers.is_empty() {
            semantic_tokens_data.update = None;
        }
        let query_generation = semantic_tokens_data.generation;

        if let Some((updating_for, task)) = &semantic_tokens_data.update
            && !version_queried_for.changed_since(updating_for)
        {
            return task.clone();
        }

        let mut servers_to_fetch = refreshed_servers;
        servers_to_fetch.extend(missing_servers);
        let rebuild_from_cache_only = cache_invalidated && servers_to_fetch.is_empty();
        let for_server = if servers_to_fetch.len() == 1 {
            servers_to_fetch.iter().next().copied()
        } else {
            // With multiple servers refreshed, query all of them instead of fanning out
            // filtered queries — the non-refreshed ones kept their tokens and answer
            // with cheap deltas.
            None
        };
        if !rebuild_from_cache_only {
            semantic_tokens_data
                .fetched_servers
                .extend(match for_server {
                    Some(server_id) => HashSet::from_iter([server_id]),
                    None => current_servers,
                });
        }
        let new_tokens = if rebuild_from_cache_only {
            Task::ready(None)
        } else {
            self.fetch_semantic_tokens_for_buffer(&buffer, for_server, cx)
        };

        let task_buffer = buffer.clone();
        let task_version_queried_for = version_queried_for.clone();
        let task = cx
            .spawn(async move |lsp_store, cx| {
                let buffer = task_buffer;
                let version_queried_for = task_version_queried_for;
                let res = if let Some(new_tokens) = new_tokens.await {
                    let (raw_tokens, buffer_snapshot) = lsp_store
                        .update(cx, |lsp_store, cx| {
                            let lsp_data = lsp_store.latest_lsp_data(&buffer, cx);
                            let semantic_tokens_data =
                                lsp_data.semantic_tokens.get_or_insert_default();

                            if version_queried_for == lsp_data.buffer_version
                                && semantic_tokens_data.generation == query_generation
                            {
                                for (server_id, (new_tokens_response, line_ending)) in new_tokens {
                                    match new_tokens_response {
                                        SemanticTokensResponse::Full { data, result_id } => {
                                            semantic_tokens_data.raw_tokens.servers.insert(
                                                server_id,
                                                Arc::new(ServerSemanticTokens::from_full(
                                                    data,
                                                    result_id,
                                                    line_ending,
                                                )),
                                            );
                                        }
                                        SemanticTokensResponse::Delta { edits, result_id } => {
                                            if let Some(tokens) = semantic_tokens_data
                                                .raw_tokens
                                                .servers
                                                .get_mut(&server_id)
                                            {
                                                let tokens = Arc::make_mut(tokens);
                                                tokens.result_id = result_id;
                                                tokens.line_ending = line_ending;
                                                tokens.apply(&edits);
                                            }
                                        }
                                    }
                                }
                            }
                            let buffer_snapshot =
                                buffer.read_with(cx, |buffer, _| buffer.snapshot());
                            (semantic_tokens_data.raw_tokens.clone(), buffer_snapshot)
                        })
                        .map_err(Arc::new)?;
                    Some(
                        cx.background_spawn(raw_to_buffer_semantic_tokens(
                            raw_tokens,
                            buffer_snapshot.text.clone(),
                        ))
                        .await,
                    )
                } else {
                    let remaining_tokens = lsp_store.update(cx, |lsp_store, cx| {
                        let mut remaining_tokens = None;
                        if let Some(current_lsp_data) =
                            lsp_store.current_lsp_data(buffer.read(cx).remote_id())
                            && current_lsp_data.buffer_version == version_queried_for
                            && let Some(semantic_tokens) = current_lsp_data.semantic_tokens.as_mut()
                            && semantic_tokens.generation == query_generation
                        {
                            if rebuild_from_cache_only {
                                let buffer_snapshot =
                                    buffer.read_with(cx, |buffer, _| buffer.snapshot());
                                remaining_tokens =
                                    Some((semantic_tokens.raw_tokens.clone(), buffer_snapshot));
                            } else if for_server.is_none()
                                || semantic_tokens.raw_tokens.servers.is_empty()
                            {
                                semantic_tokens.evict_all();
                            } else {
                                // A targeted fetch that sent no requests (e.g. the server
                                // lost the capability or does not serve this buffer) must
                                // not drop the other servers' cached tokens.
                                let buffer_snapshot =
                                    buffer.read_with(cx, |buffer, _| buffer.snapshot());
                                remaining_tokens =
                                    Some((semantic_tokens.raw_tokens.clone(), buffer_snapshot));
                            }
                        }
                        remaining_tokens
                    })?;
                    match remaining_tokens {
                        Some((raw_tokens, buffer_snapshot)) => Some(
                            cx.background_spawn(raw_to_buffer_semantic_tokens(
                                raw_tokens,
                                buffer_snapshot.text.clone(),
                            ))
                            .await,
                        ),
                        None => None,
                    }
                };
                Ok(BufferSemanticTokens { tokens: res })
            })
            .shared();

        self.latest_lsp_data(&buffer, cx)
            .semantic_tokens
            .get_or_insert_default()
            .update = Some((version_queried_for, task.clone()));

        task
    }

    pub(super) fn fetch_semantic_tokens_for_buffer(
        &mut self,
        buffer: &Entity<Buffer>,
        for_server: Option<LanguageServerId>,
        cx: &mut Context<Self>,
    ) -> Task<Option<HashMap<LanguageServerId, (SemanticTokensResponse, LineEnding)>>> {
        if let Some((client, upstream_project_id)) = self.upstream_client() {
            let request = SemanticTokensFull { for_server };
            if !self.is_capable_for_proto_request(buffer, &request, cx) {
                return Task::ready(None);
            }

            let request_timeout = ProjectSettings::get_global(cx)
                .global_lsp_settings
                .get_request_timeout();
            let request_task = client.request_lsp(
                upstream_project_id,
                None,
                request_timeout,
                cx.background_executor().clone(),
                request.to_proto(upstream_project_id, buffer.read(cx)),
            );
            // Remote guests do not receive the host's per-server document snapshots.
            let line_ending = buffer.read(cx).line_ending();
            let buffer = buffer.clone();
            cx.spawn(async move |weak_lsp_store, cx| {
                let lsp_store = weak_lsp_store.upgrade()?;
                let tokens = join_all(
                    request_task
                        .await
                        .log_err()
                        .flatten()
                        .map(|response| response.payload)
                        .unwrap_or_default()
                        .into_iter()
                        .map(|response| {
                            let server_id = LanguageServerId::from_proto(response.server_id);
                            let response = request.response_from_proto(
                                response.response,
                                lsp_store.clone(),
                                buffer.clone(),
                                cx.clone(),
                            );
                            async move {
                                match response.await {
                                    Ok(tokens) => Some((server_id, (tokens, line_ending))),
                                    Err(e) => {
                                        log::error!("Failed to query remote semantic tokens for server {server_id:?}: {e:#}");
                                        None
                                    }
                                }
                            }
                        }),
                )
                .await
                .into_iter()
                .flatten()
                .collect();
                Some(tokens)
            })
        } else {
            let full_request = SemanticTokensFull { for_server: None };
            let token_tasks = self
                .language_server_ids_for_request(buffer, &full_request, cx)
                .into_iter()
                .filter(|&server_id| {
                    for_server.is_none_or(|for_server_id| for_server_id == server_id)
                })
                .map(|server_id| {
                    let line_ending =
                        self.semantic_token_document_line_ending(buffer, server_id, cx);
                    let request_task = match self.semantic_tokens_result_id(server_id, buffer, cx) {
                        Some(result_id) => {
                            let delta_request = SemanticTokensDelta {
                                previous_result_id: result_id,
                            };
                            if self
                                .language_server_ids_for_request(buffer, &delta_request, cx)
                                .contains(&server_id)
                            {
                                self.request_lsp(
                                    buffer.clone(),
                                    LanguageServerToQuery::Other(server_id),
                                    delta_request,
                                    cx,
                                )
                            } else {
                                self.request_lsp(
                                    buffer.clone(),
                                    LanguageServerToQuery::Other(server_id),
                                    SemanticTokensFull {
                                        for_server: Some(server_id),
                                    },
                                    cx,
                                )
                            }
                        }
                        None => self.request_lsp(
                            buffer.clone(),
                            LanguageServerToQuery::Other(server_id),
                            SemanticTokensFull {
                                for_server: Some(server_id),
                            },
                            cx,
                        ),
                    };
                    async move { (server_id, request_task.await, line_ending) }
                })
                .collect::<Vec<_>>();
            if token_tasks.is_empty() {
                return Task::ready(None);
            }

            cx.background_spawn(async move {
                Some(
                    join_all(token_tasks)
                        .await
                        .into_iter()
                        .flat_map(|(server_id, response, line_ending)| {
                            match response {
                                Ok(tokens) => Some((server_id, (tokens, line_ending))),
                                Err(e) => {
                                    log::error!("Failed to query remote semantic tokens for server {server_id:?}: {e:#}");
                                    None
                                }
                            }
                        })
                        .collect()
                )
            })
        }
    }

    /// Marks the server's semantic tokens as refresh-pending in every buffer, to be
    /// invalidated by the next query, and notifies the observers.
    pub(crate) fn refresh_semantic_tokens(
        &mut self,
        server_id: LanguageServerId,
        cx: &mut Context<Self>,
    ) {
        for lsp_data in self.lsp_data.values_mut() {
            if let Some(semantic_tokens) = &mut lsp_data.semantic_tokens {
                semantic_tokens.pending_refreshes.insert(server_id);
            }
        }
        cx.emit(LspStoreEvent::RefreshSemanticTokens { server_id });
        if let Some((client, project_id)) = self.downstream_client.as_ref() {
            client
                .send(proto::RefreshSemanticTokens {
                    project_id: *project_id,
                    server_id: server_id.to_proto(),
                    request_id: Some(super::next_wire_refresh_request_id()),
                })
                .log_err();
        }
    }

    pub(crate) async fn handle_refresh_semantic_tokens(
        lsp_store: Entity<Self>,
        envelope: TypedEnvelope<proto::RefreshSemanticTokens>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        lsp_store.update(&mut cx, |lsp_store, cx| {
            lsp_store.refresh_semantic_tokens(
                LanguageServerId::from_proto(envelope.payload.server_id),
                cx,
            );
        });
        Ok(proto::Ack {})
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn semantic_token_servers(&self, buffer_id: text::BufferId) -> Vec<LanguageServerId> {
        let mut servers = self
            .lsp_data
            .get(&buffer_id)
            .and_then(|lsp_data| lsp_data.semantic_tokens.as_ref())
            .map(|semantic_tokens| {
                semantic_tokens
                    .raw_tokens
                    .servers
                    .keys()
                    .copied()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        servers.sort();
        servers
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn semantic_token_data(
        &self,
        buffer_id: text::BufferId,
    ) -> Vec<(LanguageServerId, Vec<u32>)> {
        let mut data = self
            .lsp_data
            .get(&buffer_id)
            .and_then(|lsp_data| lsp_data.semantic_tokens.as_ref())
            .map(|semantic_tokens| {
                semantic_tokens
                    .raw_tokens
                    .servers
                    .iter()
                    .map(|(server_id, tokens)| (*server_id, tokens.data.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        data.sort_by_key(|(server_id, _)| *server_id);
        data
    }

    fn semantic_token_document_line_ending(
        &self,
        buffer: &Entity<Buffer>,
        server_id: LanguageServerId,
        cx: &App,
    ) -> LineEnding {
        let buffer = buffer.read(cx);
        self.as_local()
            .and_then(|local| {
                local
                    .buffer_snapshots
                    .get(&buffer.remote_id())
                    .and_then(|snapshots_by_server| snapshots_by_server.get(&server_id))
                    .and_then(|snapshots| snapshots.last())
                    .map(|snapshot| snapshot.snapshot.line_ending())
            })
            .unwrap_or_else(|| buffer.line_ending())
    }

    fn semantic_tokens_result_id(
        &mut self,
        server_id: LanguageServerId,
        buffer: &Entity<Buffer>,
        cx: &mut App,
    ) -> Option<SharedString> {
        self.latest_lsp_data(buffer, cx)
            .semantic_tokens
            .as_ref()?
            .raw_tokens
            .servers
            .get(&server_id)?
            .result_id
            .clone()
    }

    pub fn get_or_create_token_stylizer(
        &mut self,
        server_id: LanguageServerId,
        language: Option<&LanguageName>,
        cx: &mut App,
    ) -> Option<&SemanticTokenStylizer> {
        let key = (server_id, language.cloned());
        let legend = self.semantic_tokens_legend(server_id, language)?;
        let up_to_date = self
            .semantic_token_config
            .stylizers
            .get(&key)
            .is_some_and(|(cached_legend, _)| cached_legend == legend);
        if !up_to_date {
            let legend = legend.clone();
            let language_rules = language.and_then(|language| {
                SettingsStore::global(cx).language_semantic_token_rules(language.as_ref())
            });
            let stylizer = SemanticTokenStylizer::new(server_id, &legend, language_rules, cx);
            self.semantic_token_config
                .stylizers
                .insert(key.clone(), (legend, stylizer));
        }
        self.semantic_token_config
            .stylizers
            .get(&key)
            .map(|(_, stylizer)| stylizer)
    }

    fn semantic_tokens_legend(
        &self,
        server_id: LanguageServerId,
        language: Option<&LanguageName>,
    ) -> Option<&lsp::SemanticTokensLegend> {
        if let Some(local) = self.as_local()
            && let Some(language) = language
            && let Some(LanguageServerState::Running { adapter, .. }) =
                local.language_servers.get(&server_id)
        {
            let context = document_selector_context_for_language(language, adapter);
            if let Some(registrations) = local
                .language_server_dynamic_registrations
                .get(&server_id)
                .and_then(|registrations| {
                    registrations
                        .text_documents
                        .get("textDocument/semanticTokens")
                })
            {
                for registration in registrations.values().rev() {
                    if document_selector_matches(registration.document_selector.as_ref(), &context)
                        && let Some(provider) = registration
                            .server_capabilities
                            .semantic_tokens_provider
                            .as_ref()
                    {
                        return Some(semantic_tokens_provider_legend(provider));
                    }
                }
            }
            if let Some(provider) = local
                .initial_server_capabilities
                .get(&server_id)
                .and_then(|capabilities| capabilities.semantic_tokens_provider.as_ref())
            {
                return Some(semantic_tokens_provider_legend(provider));
            }
        }

        if let Some(initial_capabilities) = self.lsp_server_initial_capabilities.get(&server_id) {
            let context = self.remote_document_selector_context(
                server_id,
                language,
                DocumentSelectorPath::Unknown,
            );
            if let Some(registrations) = self
                .lsp_server_text_document_registrations
                .get(&server_id)
                .and_then(|registrations| registrations.get("textDocument/semanticTokens"))
            {
                // Token indices are only meaningful with the provider's legend, so do not
                // guess when the guest cannot reconstruct the host's selector context.
                for registration in registrations.values().rev() {
                    let matches = match context.as_ref() {
                        Some(context) => document_selector_matches(
                            registration.document_selector.as_ref(),
                            context,
                        ),
                        None if registration.document_selector.is_none() => true,
                        None => return None,
                    };
                    if matches
                        && let Some(provider) = registration
                            .server_capabilities
                            .semantic_tokens_provider
                            .as_ref()
                    {
                        return Some(semantic_tokens_provider_legend(provider));
                    }
                }
            }

            let provider = initial_capabilities.semantic_tokens_provider.as_ref()?;
            return Some(semantic_tokens_provider_legend(provider));
        }

        let tokens_provider = self
            .lsp_server_capabilities
            .get(&server_id)?
            .semantic_tokens_provider
            .as_ref()?;
        Some(semantic_tokens_provider_legend(tokens_provider))
    }
}

fn semantic_tokens_provider_legend(
    provider: &lsp::SemanticTokensServerCapabilities,
) -> &lsp::SemanticTokensLegend {
    match provider {
        lsp::SemanticTokensServerCapabilities::SemanticTokensOptions(options) => &options.legend,
        lsp::SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(options) => {
            &options.semantic_tokens_options.legend
        }
    }
}

pub type SemanticTokensTask =
    Shared<Task<std::result::Result<BufferSemanticTokens, Arc<anyhow::Error>>>>;

#[derive(Debug, Default, Clone)]
pub struct BufferSemanticTokens {
    pub tokens: Option<HashMap<LanguageServerId, Arc<[BufferSemanticToken]>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenType(pub u32);

#[derive(Debug, Clone)]
pub struct BufferSemanticToken {
    /// The range of the token in the buffer.
    ///
    /// Guaranteed to contain a buffer id.
    pub range: Range<Anchor>,
    pub token_type: TokenType,
    pub token_modifiers: u32,
}

pub struct SemanticTokenStylizer {
    server_id: LanguageServerId,
    rules_by_token_type: HashMap<TokenType, Vec<SemanticTokenRule>>,
    token_type_names: HashMap<TokenType, SharedString>,
    modifier_mask: HashMap<SharedString, u32>,
}

impl SemanticTokenStylizer {
    pub fn new(
        server_id: LanguageServerId,
        legend: &lsp::SemanticTokensLegend,
        language_rules: Option<&SemanticTokenRules>,
        cx: &App,
    ) -> Self {
        let token_types: HashMap<TokenType, SharedString> = legend
            .token_types
            .iter()
            .enumerate()
            .map(|(i, token_type)| {
                (
                    TokenType(i as u32),
                    SharedString::from(token_type.as_str().to_string()),
                )
            })
            .collect();
        let modifier_mask: HashMap<SharedString, u32> = legend
            .token_modifiers
            .iter()
            .enumerate()
            .map(|(i, modifier)| (SharedString::from(modifier.as_str().to_string()), 1 << i))
            .collect();

        let global_rules = &ProjectSettings::get_global(cx)
            .global_lsp_settings
            .semantic_token_rules;
        let default_rules = cx.global::<DefaultSemanticTokenRules>();

        let rules_by_token_type = token_types
            .iter()
            .map(|(index, token_type_name)| {
                let filter = |rule: &&SemanticTokenRule| {
                    rule.token_type
                        .as_ref()
                        .is_none_or(|rule_token_type| rule_token_type == token_type_name.as_ref())
                };
                let matching_rules: Vec<SemanticTokenRule> = global_rules
                    .rules
                    .iter()
                    .chain(language_rules.into_iter().flat_map(|lr| &lr.rules))
                    .chain(default_rules.0.rules.iter())
                    .rev()
                    .filter(filter)
                    .cloned()
                    .collect();
                (*index, matching_rules)
            })
            .collect();

        SemanticTokenStylizer {
            server_id,
            rules_by_token_type,
            token_type_names: token_types,
            modifier_mask,
        }
    }

    pub fn server_id(&self) -> LanguageServerId {
        self.server_id
    }

    pub fn token_type_name(&self, token_type: TokenType) -> Option<&SharedString> {
        self.token_type_names.get(&token_type)
    }

    pub fn has_modifier(&self, token_modifiers: u32, modifier: &str) -> bool {
        let Some(mask) = self.modifier_mask.get(modifier) else {
            return false;
        };
        (token_modifiers & mask) != 0
    }

    pub fn token_modifiers(&self, token_modifiers: u32) -> Option<String> {
        let modifiers: Vec<&str> = self
            .modifier_mask
            .iter()
            .filter(|(_, mask)| (token_modifiers & *mask) != 0)
            .map(|(name, _)| name.as_ref())
            .collect();
        if modifiers.is_empty() {
            None
        } else {
            Some(modifiers.join(", "))
        }
    }

    pub fn rules_for_token(&self, token_type: TokenType) -> Option<&[SemanticTokenRule]> {
        self.rules_by_token_type
            .get(&token_type)
            .map(|v| v.as_slice())
    }
}

fn semantic_token_end_offset(
    buffer_snapshot: &text::BufferSnapshot,
    start: PointUtf16,
    start_offset: OffsetUtf16,
    length: u32,
    line_ending: LineEnding,
) -> usize {
    let candidate_end = start_offset + OffsetUtf16(length as usize);
    let candidate_byte_offset = buffer_snapshot.offset_utf16_to_offset(candidate_end);
    if line_ending != LineEnding::Windows {
        return candidate_byte_offset;
    }

    let candidate_row = buffer_snapshot.offset_to_point(candidate_byte_offset).row;
    if candidate_row == start.row {
        // A CRLF token that stays on its starting line has the same UTF-16 length in
        // the LF-normalized buffer, so the naive end offset is already correct.
        return candidate_byte_offset;
    }

    // LSP lengths are measured against the document text sent to the server.
    // For CRLF files that text uses `\r\n`, while the buffer stores `\n`.
    let server_end = start_offset.0 + start.row as usize + length as usize;
    let mut low = start.row;
    let mut high = candidate_row;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if crlf_server_offset_at_row_start(buffer_snapshot, mid) <= server_end {
            low = mid;
        } else {
            high = mid - 1;
        }
    }

    let row = low;
    let row_start = crlf_server_offset_at_row_start(buffer_snapshot, row);
    let line_end_column = buffer_snapshot
        .clip_point_utf16(Unclipped(PointUtf16::new(row, u32::MAX)), Bias::Left)
        .column;
    let column = server_end
        .saturating_sub(row_start)
        .min(line_end_column as usize) as u32;
    buffer_snapshot.point_utf16_to_offset(
        buffer_snapshot.clip_point_utf16(Unclipped(PointUtf16::new(row, column)), Bias::Left),
    )
}

fn crlf_server_offset_at_row_start(buffer_snapshot: &text::BufferSnapshot, row: u32) -> usize {
    buffer_snapshot.point_to_offset_utf16(Point::new(row, 0)).0 + row as usize
}

async fn raw_to_buffer_semantic_tokens(
    raw_tokens: RawSemanticTokens,
    buffer_snapshot: text::BufferSnapshot,
) -> HashMap<LanguageServerId, Arc<[BufferSemanticToken]>> {
    let mut res = HashMap::default();
    for (&server_id, server_tokens) in &raw_tokens.servers {
        let mut last = 0;
        // We don't do `collect` here due to the filter map not pre-allocating
        // we'd rather over allocate here than not since we have to re-allocate into an arc slice anyways
        let mut buffer_tokens = Vec::with_capacity(server_tokens.data.len() / 5);
        let mut tokens = server_tokens.tokens();
        // 5000 was chosen by profiling, on a decent machine this will take about 1ms per chunk
        // This is to avoid blocking the main thread for hundreds of milliseconds at a time for very big files
        // If we every change the below code to not query the underlying rope 6 times per token we can bump this up
        const CHUNK_LEN: usize = 5000;
        loop {
            let mut changed = false;
            let chunk = tokens
                .by_ref()
                .take(CHUNK_LEN)
                .inspect(|_| changed = true)
                .filter_map(|token| {
                    if token.length == 0 {
                        return None;
                    }

                    let start = Unclipped(PointUtf16::new(token.line, token.start));
                    let clipped_start = buffer_snapshot.clip_point_utf16(start, Bias::Left);
                    let start_offset = buffer_snapshot
                        .as_rope()
                        .point_utf16_to_offset_utf16(clipped_start);
                    let start = buffer_snapshot
                        .as_rope()
                        .offset_utf16_to_offset(start_offset);
                    if start < last {
                        return None;
                    }

                    let end = semantic_token_end_offset(
                        &buffer_snapshot,
                        clipped_start,
                        start_offset,
                        token.length,
                        server_tokens.line_ending,
                    );
                    last = end;

                    if start == end {
                        return None;
                    }

                    Some(BufferSemanticToken {
                        range: buffer_snapshot.anchor_range_inside(start..end),
                        token_type: token.token_type,
                        token_modifiers: token.token_modifiers,
                    })
                });
            buffer_tokens.extend(chunk);

            if !changed {
                break;
            }
            yield_now().await;
        }

        res.insert(server_id, buffer_tokens.into());
    }
    res
}

#[derive(Default, Debug)]
pub struct SemanticTokensData {
    pub(super) raw_tokens: RawSemanticTokens,
    pub(super) pending_refreshes: HashSet<LanguageServerId>,
    fetched_servers: HashSet<LanguageServerId>,
    update: Option<(Global, SemanticTokensTask)>,
    /// Bumped on every eviction so that fetches started against the evicted state
    /// cannot write their stale results into the new one.
    generation: u64,
}

impl SemanticTokensData {
    pub(super) fn remove_server_data(&mut self, server_id: LanguageServerId) {
        self.raw_tokens.servers.remove(&server_id);
        self.pending_refreshes.remove(&server_id);
        self.fetched_servers.remove(&server_id);
        self.update = None;
        self.generation += 1;
    }

    fn evict_all(&mut self) {
        self.raw_tokens.servers.clear();
        self.fetched_servers.clear();
        self.update = None;
        self.generation += 1;
    }
}

/// All the semantic token tokens for a buffer.
///
/// This aggregates semantic tokens from multiple language servers in a specific order.
/// Semantic tokens later in the list will override earlier ones in case of overlap.
#[derive(Default, Debug, Clone)]
pub(super) struct RawSemanticTokens {
    pub servers: HashMap<lsp::LanguageServerId, Arc<ServerSemanticTokens>>,
}

/// All the semantic tokens for a buffer, from a single language server.
#[derive(Debug, Clone)]
pub struct ServerSemanticTokens {
    /// Each value is:
    /// data[5*i] - deltaLine: token line number, relative to the start of the previous token
    /// data[5*i+1] - deltaStart: token start character, relative to the start of the previous token (relative to 0 or the previous token’s start if they are on the same line)
    /// data[5*i+2] - length: the length of the token.
    /// data[5*i+3] - tokenType: will be looked up in SemanticTokensLegend.tokenTypes. We currently ask that tokenType < 65536.
    /// data[5*i+4] - tokenModifiers: each set bit will be looked up in SemanticTokensLegend.tokenModifiers
    ///
    /// See https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/ for more.
    data: Vec<u32>,

    pub(crate) result_id: Option<SharedString>,
    /// Line ending of the document this server computed these tokens against.
    line_ending: LineEnding,
}

pub struct SemanticTokensIter<'a> {
    prev: Option<(u32, u32)>,
    data: ChunksExact<'a, u32>,
}

// A single item from `data`.
struct SemanticTokenValue {
    delta_line: u32,
    delta_start: u32,
    length: u32,
    token_type: TokenType,
    token_modifiers: u32,
}

/// A semantic token, independent of its position.
#[derive(Debug, PartialEq, Eq)]
pub struct SemanticToken {
    pub line: u32,
    pub start: u32,
    pub length: u32,
    pub token_type: TokenType,
    pub token_modifiers: u32,
}

impl ServerSemanticTokens {
    pub fn from_full(
        data: Vec<u32>,
        result_id: Option<SharedString>,
        line_ending: LineEnding,
    ) -> Self {
        ServerSemanticTokens {
            data,
            result_id,
            line_ending,
        }
    }

    pub(crate) fn apply(&mut self, edits: &[SemanticTokensEdit]) {
        for edit in edits {
            let start = (edit.start as usize).min(self.data.len());
            let end = (start + edit.delete_count as usize).min(self.data.len());
            self.data.splice(start..end, edit.data.iter().copied());
        }
    }

    pub fn tokens(&self) -> SemanticTokensIter<'_> {
        SemanticTokensIter {
            prev: None,
            data: self.data.chunks_exact(5),
        }
    }
}

impl Iterator for SemanticTokensIter<'_> {
    type Item = SemanticToken;

    fn next(&mut self) -> Option<Self::Item> {
        let chunk = self.data.next()?;
        let token = SemanticTokenValue {
            delta_line: chunk[0],
            delta_start: chunk[1],
            length: chunk[2],
            token_type: TokenType(chunk[3]),
            token_modifiers: chunk[4],
        };

        let (line, start) = if let Some((last_line, last_start)) = self.prev {
            let line = last_line + token.delta_line;
            let start = if token.delta_line == 0 {
                last_start + token.delta_start
            } else {
                token.delta_start
            };
            (line, start)
        } else {
            (token.delta_line, token.delta_start)
        };

        self.prev = Some((line, start));

        Some(SemanticToken {
            line,
            start,
            length: token.length,
            token_type: token.token_type,
            token_modifiers: token.token_modifiers,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp_command::SemanticTokensEdit;
    use lsp::SEMANTIC_TOKEN_MODIFIERS;
    use text::OffsetRangeExt as _;

    fn modifier_names(bits: u32) -> String {
        if bits == 0 {
            return "-".to_string();
        }
        let names: Vec<&str> = SEMANTIC_TOKEN_MODIFIERS
            .iter()
            .enumerate()
            .filter(|(i, _)| bits & (1 << i) != 0)
            .map(|(_, m)| m.as_str())
            .collect();

        // Check for unknown bits
        let known_bits = (1u32 << SEMANTIC_TOKEN_MODIFIERS.len()) - 1;
        let unknown = bits & !known_bits;

        if unknown != 0 {
            let mut result = names.join("+");
            if !result.is_empty() {
                result.push('+');
            }
            result.push_str(&format!("?0x{:x}", unknown));
            result
        } else {
            names.join("+")
        }
    }

    /// Debug tool: parses semantic token JSON from LSP and prints human-readable output.
    ///
    /// Usage: Paste JSON into `json_input`, then run:
    ///   cargo test -p project debug_parse_tokens -- --nocapture --ignored
    ///
    /// Accepts either:
    /// - Full LSP response: `{"jsonrpc":"2.0","id":1,"result":{"data":[...]}}`
    /// - Just the data array: `[0,0,5,1,0,...]`
    ///
    /// For delta responses, paste multiple JSON messages (one per line) and they
    /// will be applied in sequence.
    ///
    /// Token encoding (5 values per token):
    ///   [deltaLine, deltaStart, length, tokenType, tokenModifiers]
    #[test]
    #[ignore] // Run with: cargo test -p project debug_parse_tokens -- --nocapture --ignored
    fn debug_parse_tokens() {
        // ============================================================
        // PASTE YOUR JSON HERE (one message per line for sequences)
        // Comments starting with // are ignored
        // ============================================================
        let json_input = r#"
// === EXAMPLE 1: Full response (LSP spec example) ===
// 3 tokens: property at line 2, type at line 2, class at line 5
{"jsonrpc":"2.0","id":1,"result":{"resultId":"1","data":[2,5,3,9,3,0,5,4,6,0,3,2,7,1,0]}}

// === EXAMPLE 2: Delta response ===
// User added empty line at start of file, so all tokens shift down by 1 line.
// This changes first token's deltaLine from 2 to 3 (edit at index 0).
{"jsonrpc":"2.0","id":2,"result":{"resultId":"2","edits":[{"start":0,"deleteCount":1,"data":[3]}]}}

// === EXAMPLE 3: Another delta ===
// User added a new token. Insert 5 values at position 5 (after first token).
// New token: same line as token 1, 2 chars after it ends, len 5, type=function(12), mods=definition(2)
{"jsonrpc":"2.0","id":3,"result":{"resultId":"3","edits":[{"start":5,"deleteCount":0,"data":[0,2,5,12,2]}]}}
        "#;
        // Accepted formats:
        // - Full response: {"result":{"data":[...]}}
        // - Delta response: {"result":{"edits":[{"start":N,"deleteCount":N,"data":[...]}]}}
        // - Just array: [0,0,5,1,0,...]

        // ============================================================
        // PROCESSING
        // ============================================================
        let mut current_data: Vec<u32> = Vec::new();
        let mut result_id: Option<String> = None;

        for line in json_input.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with("//") {
                continue;
            }

            let parsed: serde_json::Value =
                serde_json::from_str(line).expect("Failed to parse JSON");

            // Try to extract data from various JSON shapes
            let (data, edits, new_result_id) = extract_semantic_tokens(&parsed);

            if let Some(new_id) = new_result_id {
                result_id = Some(new_id);
            }

            if let Some(full_data) = data {
                println!("\n{}", "=".repeat(70));
                println!("FULL RESPONSE (resultId: {:?})", result_id);
                current_data = full_data;
            } else if let Some(delta_edits) = edits {
                println!("\n{}", "=".repeat(70));
                println!(
                    "DELTA RESPONSE: {} edit(s) (resultId: {:?})",
                    delta_edits.len(),
                    result_id
                );
                for (i, edit) in delta_edits.iter().enumerate() {
                    println!(
                        "  [{}] start={}, delete={}, insert {} values",
                        i,
                        edit.start,
                        edit.delete_count,
                        edit.data.len()
                    );
                }
                let mut tokens =
                    ServerSemanticTokens::from_full(current_data.clone(), None, LineEnding::Unix);
                tokens.apply(&delta_edits);
                current_data = tokens.data;
            }
        }

        // Print parsed tokens
        println!(
            "\nDATA: {} values = {} tokens",
            current_data.len(),
            current_data.len() / 5
        );
        println!("\nPARSED TOKENS:");
        println!("{:-<100}", "");
        println!(
            "{:>5} {:>6} {:>4}  {:<15} {}",
            "LINE", "START", "LEN", "TYPE", "MODIFIERS"
        );
        println!("{:-<100}", "");

        let tokens = ServerSemanticTokens::from_full(current_data, None, LineEnding::Unix);
        for token in tokens.tokens() {
            println!(
                "{:>5} {:>6} {:>4}  {:<15} {}",
                token.line,
                token.start,
                token.length,
                token.token_type.0,
                modifier_names(token.token_modifiers),
            );
        }
        println!("{:-<100}", "");
        println!("{}\n", "=".repeat(100));
    }

    fn extract_semantic_tokens(
        value: &serde_json::Value,
    ) -> (
        Option<Vec<u32>>,
        Option<Vec<SemanticTokensEdit>>,
        Option<String>,
    ) {
        // Try as array directly: [1,2,3,...]
        if let Some(arr) = value.as_array() {
            let data: Vec<u32> = arr
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as u32))
                .collect();
            return (Some(data), None, None);
        }

        // Try as LSP response: {"result": {"data": [...]} } or {"result": {"edits": [...]}}
        let result = value.get("result").unwrap_or(value);
        let result_id = result
            .get("resultId")
            .and_then(|v| v.as_str())
            .map(String::from);

        // Full response with data
        if let Some(data_arr) = result.get("data").and_then(|v| v.as_array()) {
            let data: Vec<u32> = data_arr
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as u32))
                .collect();
            return (Some(data), None, result_id);
        }

        // Delta response with edits
        if let Some(edits_arr) = result.get("edits").and_then(|v| v.as_array()) {
            let edits: Vec<SemanticTokensEdit> = edits_arr
                .iter()
                .filter_map(|e| {
                    Some(SemanticTokensEdit {
                        start: e.get("start")?.as_u64()? as u32,
                        delete_count: e.get("deleteCount")?.as_u64()? as u32,
                        data: e
                            .get("data")
                            .and_then(|d| d.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_u64().map(|n| n as u32))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                })
                .collect();
            return (None, Some(edits), result_id);
        }

        (None, None, result_id)
    }

    #[test]
    fn parses_sample_tokens() {
        // Example from the spec: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_semanticTokens
        let tokens = ServerSemanticTokens::from_full(
            vec![2, 5, 3, 0, 3, 0, 5, 4, 1, 0, 3, 2, 7, 2, 0],
            None,
            LineEnding::Unix,
        )
        .tokens()
        .collect::<Vec<SemanticToken>>();

        // The spec uses 1-based line numbers, and 0-based character numbers. This test uses 0-based for both.
        assert_eq!(
            tokens,
            &[
                SemanticToken {
                    line: 2,
                    start: 5,
                    length: 3,
                    token_type: TokenType(0),
                    token_modifiers: 3
                },
                SemanticToken {
                    line: 2,
                    start: 10,
                    length: 4,
                    token_type: TokenType(1),
                    token_modifiers: 0
                },
                SemanticToken {
                    line: 5,
                    start: 2,
                    length: 7,
                    token_type: TokenType(2),
                    token_modifiers: 0
                }
            ]
        );
    }

    #[test]
    fn applies_delta_edit() {
        // Example from the spec: https://microsoft.github.io/language-server-protocol/specifications/lsp/3.17/specification/#textDocument_semanticTokens
        // After a user types a new empty line at the beginning of the file,
        // the tokens shift down by one line. The delta edit transforms
        // [2,5,3,0,3, 0,5,4,1,0, 3,2,7,2,0] into [3,5,3,0,3, 0,5,4,1,0, 3,2,7,2,0]
        // by replacing the first element (deltaLine of first token) from 2 to 3.

        let mut tokens = ServerSemanticTokens::from_full(
            vec![2, 5, 3, 0, 3, 0, 5, 4, 1, 0, 3, 2, 7, 2, 0],
            None,
            LineEnding::Unix,
        );

        tokens.apply(&[SemanticTokensEdit {
            start: 0,
            delete_count: 1,
            data: vec![3],
        }]);

        let result = tokens.tokens().collect::<Vec<SemanticToken>>();

        assert_eq!(
            result,
            &[
                SemanticToken {
                    line: 3,
                    start: 5,
                    length: 3,
                    token_type: TokenType(0),
                    token_modifiers: 3
                },
                SemanticToken {
                    line: 3,
                    start: 10,
                    length: 4,
                    token_type: TokenType(1),
                    token_modifiers: 0
                },
                SemanticToken {
                    line: 6,
                    start: 2,
                    length: 7,
                    token_type: TokenType(2),
                    token_modifiers: 0
                }
            ]
        );
    }

    fn resolved_token_ranges(
        text: &str,
        data: Vec<u32>,
    ) -> (text::BufferSnapshot, Vec<Range<usize>>) {
        let buffer = text::Buffer::new(
            text::ReplicaId::LOCAL,
            text::BufferId::new(1).expect("buffer id"),
            text.to_string(),
        );
        resolved_token_ranges_for_snapshot(buffer.snapshot().clone(), data, None)
    }

    fn resolved_token_ranges_for_snapshot(
        snapshot: text::BufferSnapshot,
        data: Vec<u32>,
        token_line_ending: Option<LineEnding>,
    ) -> (text::BufferSnapshot, Vec<Range<usize>>) {
        let mut raw_tokens = RawSemanticTokens::default();
        raw_tokens.servers.insert(
            LanguageServerId(1),
            Arc::new(ServerSemanticTokens::from_full(
                data,
                None,
                token_line_ending.unwrap_or_else(|| snapshot.line_ending()),
            )),
        );
        let resolved = smol::block_on(raw_to_buffer_semantic_tokens(raw_tokens, snapshot.clone()));
        let ranges = resolved
            .get(&LanguageServerId(1))
            .expect("resolved tokens for test server")
            .iter()
            .map(|token| token.range.to_offset(&snapshot))
            .collect();
        (snapshot, ranges)
    }

    #[test]
    fn multiline_semantic_token_range_uses_buffer_line_endings() {
        // Language servers see CRLF text, so a multiline token length counts each
        // `\r\n` as two UTF-16 units. The buffer itself is LF-normalized.
        let crlf_source = "\"\"\"\r\n@author: Someone\r\n@contact: someone@sample.com\r\n\"\"\"\r\nimport struct\r\n";
        let docstring_crlf_len = 3 + 2 + 16 + 2 + 28 + 2 + 3;
        let (crlf_snapshot, crlf_ranges) = resolved_token_ranges(
            crlf_source,
            vec![0, 0, docstring_crlf_len, 0, 0, 4, 0, 6, 0, 0],
        );
        assert_eq!(crlf_snapshot.line_ending(), text::LineEnding::Windows);
        let crlf_buffer_text = crlf_snapshot.text();
        assert_eq!(
            crlf_ranges
                .first()
                .map(|range| &crlf_buffer_text[range.clone()]),
            Some("\"\"\"\n@author: Someone\n@contact: someone@sample.com\n\"\"\"")
        );
        assert_eq!(crlf_ranges.len(), 2);
        assert_eq!(&crlf_buffer_text[crlf_ranges[1].clone()], "import");

        let lf_text =
            "\"\"\"\n@author: Someone\n@contact: someone@sample.com\n\"\"\"\nimport struct\n";
        let docstring_lf_len = 3 + 1 + 16 + 1 + 28 + 1 + 3;
        let (lf_snapshot, lf_ranges) =
            resolved_token_ranges(lf_text, vec![0, 0, docstring_lf_len, 0, 0, 4, 0, 6, 0, 0]);
        assert_eq!(lf_snapshot.line_ending(), text::LineEnding::Unix);
        let lf_buffer_text = lf_snapshot.text();
        assert_eq!(
            &lf_buffer_text[lf_ranges[0].clone()],
            "\"\"\"\n@author: Someone\n@contact: someone@sample.com\n\"\"\""
        );
        assert_eq!(&lf_buffer_text[lf_ranges[1].clone()], "import");

        let (single_line_snapshot, single_line_ranges) =
            resolved_token_ranges("let value = 1\r\n", vec![0, 0, 3, 0, 0]);
        assert_eq!(
            single_line_snapshot.line_ending(),
            text::LineEnding::Windows
        );
        let single_line_text = single_line_snapshot.text();
        assert_eq!(&single_line_text[single_line_ranges[0].clone()], "let");

        // 😀 is two UTF-16 units; the CRLF after it is also two units.
        let (utf16_snapshot, utf16_ranges) =
            resolved_token_ranges("😀\r\nfoo\r\n", vec![0, 0, 2 + 2 + 3, 0, 0]);
        let utf16_text = utf16_snapshot.text();
        assert_eq!(&utf16_text[utf16_ranges[0].clone()], "😀\nfoo");
    }

    #[test]
    fn lf_tokens_keep_their_range_after_reload_to_crlf() {
        // ty computed this token against the LF document the server still has.
        // Reloading CRLF line endings updates the buffer without a didChange, so
        // the cached length must still be interpreted as LF.
        let mut buffer = text::Buffer::new(
            text::ReplicaId::LOCAL,
            text::BufferId::new(1).expect("buffer id"),
            "\"\"\"a\nb\nc\nd\"\"\"".to_string(),
        );
        assert_eq!(buffer.snapshot().line_ending(), LineEnding::Unix);
        buffer.set_line_ending(LineEnding::Windows);
        let snapshot = buffer.snapshot().clone();
        assert_eq!(snapshot.line_ending(), LineEnding::Windows);

        let (_, ranges) = resolved_token_ranges_for_snapshot(
            snapshot.clone(),
            vec![0, 0, 13, 0, 0],
            Some(LineEnding::Unix),
        );
        let text = snapshot.text();
        assert_eq!(ranges, vec![0..13]);
        assert_eq!(&text[ranges[0].clone()], "\"\"\"a\nb\nc\nd\"\"\"");
    }

    #[test]
    fn cached_tokens_use_each_servers_document_line_endings() {
        let mut buffer = text::Buffer::new(
            text::ReplicaId::LOCAL,
            text::BufferId::new(1).expect("buffer id"),
            "\"\"\"a\nb\"\"\" suffix".to_string(),
        );
        buffer.set_line_ending(LineEnding::Windows);
        let snapshot = buffer.snapshot().clone();

        let mut raw_tokens = RawSemanticTokens::default();
        raw_tokens.servers.insert(
            LanguageServerId(1),
            Arc::new(ServerSemanticTokens::from_full(
                vec![0, 0, 10, 0, 0],
                None,
                LineEnding::Windows,
            )),
        );
        raw_tokens.servers.insert(
            LanguageServerId(2),
            Arc::new(ServerSemanticTokens::from_full(
                vec![0, 0, 9, 0, 0],
                None,
                LineEnding::Unix,
            )),
        );
        let resolved = smol::block_on(raw_to_buffer_semantic_tokens(raw_tokens, snapshot.clone()));
        let range_for = |server_id| {
            resolved
                .get(&server_id)
                .expect("resolved tokens for test server")
                .iter()
                .map(|token| token.range.to_offset(&snapshot))
                .collect::<Vec<_>>()
        };
        assert_eq!(range_for(LanguageServerId(1)), vec![0..9]);
        assert_eq!(range_for(LanguageServerId(2)), vec![0..9]);
    }

    #[test]
    fn applies_out_of_bounds_delta_edit_without_panic() {
        let mut tokens = ServerSemanticTokens::from_full(
            vec![2, 5, 3, 0, 3, 0, 5, 4, 1, 0],
            None,
            LineEnding::Unix,
        );

        // start beyond data length
        tokens.apply(&[SemanticTokensEdit {
            start: 100,
            delete_count: 5,
            data: vec![1, 2, 3, 4, 5],
        }]);
        assert_eq!(
            tokens.data,
            vec![2, 5, 3, 0, 3, 0, 5, 4, 1, 0, 1, 2, 3, 4, 5]
        );

        // delete_count extends past data length
        let mut tokens =
            ServerSemanticTokens::from_full(vec![2, 5, 3, 0, 3], None, LineEnding::Unix);
        tokens.apply(&[SemanticTokensEdit {
            start: 3,
            delete_count: 100,
            data: vec![9, 9],
        }]);
        assert_eq!(tokens.data, vec![2, 5, 3, 9, 9]);

        // empty data
        let mut tokens = ServerSemanticTokens::from_full(Vec::new(), None, LineEnding::Unix);
        tokens.apply(&[SemanticTokensEdit {
            start: 0,
            delete_count: 5,
            data: vec![1, 2, 3, 4, 5],
        }]);
        assert_eq!(tokens.data, vec![1, 2, 3, 4, 5]);
    }
}
