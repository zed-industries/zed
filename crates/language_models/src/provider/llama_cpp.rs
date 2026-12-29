use anyhow::Result;
use collections::{HashMap, HashSet};
use credentials_provider::CredentialsProvider;
use fs::Fs;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use gpui::{App, AsyncApp, Context, Entity, Task, TaskExt};
use http_client::{CustomHeaders, HttpClient};
use language_model::{
    ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, InlineDescription, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionStream,
    LanguageModelEffortLevel, LanguageModelId, LanguageModelName, LanguageModelProvider,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelProviderState,
    LanguageModelRequest, LanguageModelToolChoice, LanguageModelToolChoiceSupport,
    LanguageModelToolResultContent, MessageContent, ModelRateLimiters, PromptCompactionStrategy,
    ProviderSettingsView, RateLimiter, ReasoningEffort, Role, SubPageProviderSettings, env_var,
    unavailable_error,
};
use llama_cpp::{
    LLAMA_CPP_API_URL, ModelEntry, Props, ReasoningEfforts, get_models, get_props,
    stream_chat_completion, stream_model_events,
};
pub use settings::LlamaCppAvailableModel as AvailableModel;
use settings::{Settings, SettingsStore, update_settings_file};
use std::sync::LazyLock;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use ui::{
    ButtonLike, ButtonLink, ConfiguredApiCard, Divider, List, ListBulletItem, Tooltip, prelude::*,
};
use ui_input::InputField;
use util::ResultExt;

use crate::AllLanguageModelSettings;
use language_model::chat_completion::ChatCompletionEventMapper;

const LLAMA_CPP_DOWNLOAD_URL: &str = "https://llama.app";
const LLAMA_CPP_MODELS_URL: &str = "https://huggingface.co/models?library=gguf&sort=trending";

const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("llama.cpp");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("llama.cpp");

const API_KEY_ENV_VAR_NAME: &str = "LLAMACPP_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);

/// How long to wait before reconnecting to `/models/sse` after the stream ends.
const MODEL_EVENT_RECONNECT_INTERVAL: Duration = Duration::from_secs(5);

/// Context length assumed for an unloaded router model (it can't be probed
/// without loading it). Generous so early messages work; re-discovery refines
/// it once the model loads.
const ASSUMED_UNLOADED_CONTEXT: u64 = 131_072;

#[derive(Default, Debug, Clone, PartialEq)]
pub struct LlamaCppSettings {
    pub api_url: String,
    pub auto_discover: bool,
    pub available_models: Vec<AvailableModel>,
    pub context_window: Option<u64>,
    pub custom_headers: CustomHeaders,
}

pub struct LlamaCppLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    /// Live capabilities shared with [`State`] (see [`LiveCapabilities`]).
    capability_cells: CapabilityCells,
    /// Live model-load progress shared with [`State`] (see [`LoadingProgress`]).
    loading_progress: LoadingProgress,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    fetched_models: Vec<llama_cpp::Model>,
    fetch_model_task: Option<Task<()>>,
    last_fetch_models_error: Option<String>,
    /// Router-mode task on `/models/sse`; re-runs discovery as models load/unload.
    model_event_task: Option<Task<()>>,
    /// Same `Arc` as the provider's; re-discovery keeps these cells in sync.
    capability_cells: CapabilityCells,
    /// Same `Arc` as the provider's; the event stream updates it as a model loads.
    loading_progress: LoadingProgress,
}

impl State {
    fn is_authenticated(&self) -> bool {
        !self.fetched_models.is_empty()
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = LlamaCppLanguageModelProvider::api_url(cx);
        let task = self.api_key_state.store(
            api_url,
            api_key,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        );

        self.fetched_models.clear();
        // Drop the event stream so it reconnects with the new key (re-fetch
        // below restarts it).
        self.model_event_task = None;
        write_recover(&self.loading_progress).clear();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.restart_fetch_models_task(cx))
                .ok();
            result
        })
    }

    fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = LlamaCppLanguageModelProvider::api_url(cx);
        let load_key_task = self.api_key_state.load_if_needed(
            api_url,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        );

        if self.is_authenticated() {
            return Task::ready(Ok(()));
        }

        cx.spawn(async move |this, cx| {
            match load_key_task.await {
                Ok(()) | Err(AuthenticateError::CredentialsNotFound) => {}
                Err(error) => {
                    log::warn!("failed to load llama.cpp API key: {error}");
                }
            }
            let fetch_models_task = this.update(cx, |this, cx| this.start_fetch_models(cx))?;
            match fetch_models_task.await {
                Ok(()) => Ok(()),
                Err(err) => {
                    // A refused connection means the server isn't running yet, not an error.
                    let connection_refused = err.chain().any(|cause| {
                        cause
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|io_err| {
                                io_err.kind() == std::io::ErrorKind::ConnectionRefused
                            })
                    });
                    if connection_refused {
                        Err(AuthenticateError::ConnectionRefused)
                    } else {
                        Err(AuthenticateError::Other(err))
                    }
                }
            }
        })
    }

    fn fetch_models(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let http_client = Arc::clone(&self.http_client);
        let settings = LlamaCppLanguageModelProvider::settings(cx);
        let api_url = LlamaCppLanguageModelProvider::api_url(cx);
        let api_key = self.api_key_state.key(&api_url);
        let extra_headers = settings.custom_headers.clone();

        cx.spawn(async move |this, cx| {
            let entries = get_models(
                http_client.as_ref(),
                &api_url,
                api_key.as_deref(),
                &extra_headers,
            )
            .await?;

            let is_router = entries.iter().any(ModelEntry::is_router_entry);

            // Models the server reports as loading, used below to prune stale
            // progress labels by reconciling against the live listing (a preempted
            // load or missed SSE event can skip the terminal event).
            let loading_ids: HashSet<String> = entries
                .iter()
                .filter(|entry| entry.is_loading())
                .map(|entry| entry.id.clone())
                .collect();

            let models: Vec<llama_cpp::Model> = if is_router {
                // Router mode: metadata comes from `/v1/models`, refined by
                // `/props` for the models that can answer it.
                let tasks = entries.into_iter().map(|entry| {
                    let http_client = Arc::clone(&http_client);
                    let api_url = api_url.clone();
                    let api_key = api_key.clone();
                    let extra_headers = extra_headers.clone();
                    async move {
                        let props = if entry.can_probe() {
                            get_props(
                                http_client.as_ref(),
                                &api_url,
                                api_key.as_deref(),
                                Some(&entry.id),
                                &extra_headers,
                            )
                            .await
                            .log_err()
                        } else {
                            None
                        };
                        model_from_entry(&entry, props.as_ref())
                    }
                });
                futures::stream::iter(tasks)
                    .buffer_unordered(5)
                    .collect()
                    .await
            } else {
                // Single-model mode: one `/props` call describes the loaded model.
                let props = get_props(
                    http_client.as_ref(),
                    &api_url,
                    api_key.as_deref(),
                    None,
                    &extra_headers,
                )
                .await
                .log_err();
                entries
                    .iter()
                    .map(|entry| model_from_entry(entry, props.as_ref()))
                    .collect()
            };

            this.update(cx, |this, cx| {
                this.fetched_models = models;
                let effective = compute_effective_models(
                    &this.fetched_models,
                    LlamaCppLanguageModelProvider::settings(cx),
                );
                sync_capability_cells(&this.capability_cells, &effective);
                // Drop progress labels for models no longer loading, so a stale
                // "Loading …" can't stick after a preempted load or missed event.
                write_recover(&this.loading_progress).retain(|id, _| loading_ids.contains(id));
                // Router mode loads models on demand: subscribe so capabilities
                // self-correct as they load/unload. Start it once (events trigger
                // re-discovery, not a re-spawn); single-model mode needs no stream.
                if is_router {
                    if this.model_event_task.is_none() {
                        this.start_model_event_stream(cx);
                    }
                } else {
                    this.model_event_task = None;
                }
                cx.notify();
            })
        })
    }

    /// Subscribes to `/models/sse` and re-runs discovery as models load, unload,
    /// or the list changes, so capabilities stay current. Reconnects if the stream
    /// drops; on builds without `/models/sse` the refresh is simply skipped.
    fn start_model_event_stream(&mut self, cx: &mut Context<Self>) {
        let http_client = Arc::clone(&self.http_client);
        let api_url = LlamaCppLanguageModelProvider::api_url(cx);
        let api_key = self.api_key_state.key(&api_url);
        let extra_headers = LlamaCppLanguageModelProvider::settings(cx)
            .custom_headers
            .clone();

        self.model_event_task = Some(cx.spawn(async move |this, cx| {
            loop {
                if this
                    .update(cx, |_, cx| crate::ai_disabled(cx))
                    .unwrap_or(true)
                {
                    return;
                }
                match stream_model_events(
                    http_client.as_ref(),
                    &api_url,
                    api_key.as_deref(),
                    &extra_headers,
                )
                .await
                {
                    Ok(mut events) => {
                        while let Some(event) = events.next().await {
                            let Some(event) = event.log_err() else {
                                continue;
                            };
                            if let Some(exit_code) = event.load_failure() {
                                log::error!(
                                    "llama.cpp model {} failed to load (exit code {exit_code})",
                                    event.model
                                );
                            }
                            // Loading-progress tick: record it for the selector (no
                            // re-discovery). `cx.notify()` drives `ProviderStateChanged`.
                            if let Some(progress) = event.load_progress() {
                                let label = SharedString::from(progress.progress_label());
                                if this
                                    .update(cx, |this, cx| {
                                        write_recover(&this.loading_progress)
                                            .insert(event.model.clone(), label);
                                        cx.notify();
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                                continue;
                            }
                            if !event.changes_model_state() {
                                continue;
                            }
                            // Terminal load/unload (or list change): drop the
                            // progress label and re-discover to refresh capabilities.
                            if this
                                .update(cx, |this, cx| {
                                    write_recover(&this.loading_progress).remove(&event.model);
                                    this.restart_fetch_models_task(cx);
                                })
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    // Endpoint missing (older build) or connection failed; retry after a backoff.
                    Err(error) => {
                        log::warn!("llama.cpp model event stream unavailable: {error:#}");
                    }
                }

                cx.background_executor()
                    .timer(MODEL_EVENT_RECONNECT_INTERVAL)
                    .await;
            }
        }));
    }

    fn start_fetch_models(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        if crate::ai_disabled(cx) {
            self.fetch_model_task = None;
            self.model_event_task = None;
            return Task::ready(Ok(()));
        }

        let fetch_task = self.fetch_models(cx);
        let (result_tx, result_rx) = futures::channel::oneshot::channel();
        let task = cx.spawn(async move |this, cx| {
            let result = fetch_task.await;
            this.update(cx, |this, _cx| {
                this.last_fetch_models_error =
                    result.as_ref().err().map(|error| format!("{error:#}"));
            })
            .ok();
            if let Err(result) = result_tx.send(result) {
                result.log_err();
            }
        });
        self.fetch_model_task.replace(task);

        cx.spawn(async move |_this, _cx| result_rx.await.unwrap_or(Ok(())))
    }

    fn restart_fetch_models_task(&mut self, cx: &mut Context<Self>) {
        let result = self.start_fetch_models(cx);
        cx.spawn(async move |_this, _cx| result.await.log_err())
            .detach();
    }
}

/// Capabilities that only become known once a router model loads. Re-discovery
/// updates them in a shared map, which each request reads when it is bound, so
/// a request uses the model's real values as soon as it has loaded. Image
/// support is available from `/v1/models` hints, so it is not tracked here.
#[derive(Clone, Debug, PartialEq)]
struct LiveCapabilities {
    max_tokens: u64,
    supports_tools: bool,
    supports_thinking: bool,
    reasoning_efforts: Option<ReasoningEfforts>,
}

impl LiveCapabilities {
    fn of(model: &llama_cpp::Model) -> Self {
        Self {
            max_tokens: model.max_tokens,
            supports_tools: model.supports_tools,
            supports_thinking: model.supports_thinking,
            reasoning_efforts: model.reasoning_efforts.clone(),
        }
    }
}

/// Live capabilities keyed by model name, shared by the provider and its state.
type CapabilityCells = Arc<RwLock<HashMap<String, LiveCapabilities>>>;

/// Model name → load-status label (e.g. `"Loading weights 42%"`) while a router
/// model loads, shared so the model selector can show progress. Absent once loaded.
type LoadingProgress = Arc<RwLock<HashMap<String, SharedString>>>;

/// Locks for reading, recovering instead of panicking on a poisoned lock. The
/// critical sections are infallible map ops, so poisoning is unreachable anyway.
fn read_recover<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Locks for writing; see [`read_recover`].
fn write_recover<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The exact set of models `provided_models` exposes: discovery merged with the
/// `available_models` and `context_window` overrides. Shared with re-discovery.
fn compute_effective_models(
    fetched_models: &[llama_cpp::Model],
    settings: &LlamaCppSettings,
) -> HashMap<String, llama_cpp::Model> {
    let mut models: HashMap<String, llama_cpp::Model> = HashMap::default();
    if settings.auto_discover {
        for model in fetched_models {
            let mut model = model.clone();
            if let Some(context_window) = settings.context_window {
                model.max_tokens = context_window;
            }
            models.insert(model.name.clone(), model);
        }
    }
    merge_settings_into_models(
        &mut models,
        &settings.available_models,
        settings.context_window,
    );
    models
}

/// Updates the shared capability map from the effective models, so requests
/// for a model held by an open conversation observe the new values.
fn sync_capability_cells(cells: &CapabilityCells, effective: &HashMap<String, llama_cpp::Model>) {
    let mut cells = write_recover(cells);
    for model in effective.values() {
        cells.insert(model.name.clone(), LiveCapabilities::of(model));
    }
}

/// Builds a model from a `/v1/models` entry, refined by `/props` when available.
/// Optimistic capabilities are assumed until re-discovered on load.
fn model_from_entry(entry: &ModelEntry, props: Option<&Props>) -> llama_cpp::Model {
    let max_tokens = props
        .and_then(Props::context_length)
        .or_else(|| entry.meta.as_ref().and_then(|meta| meta.n_ctx))
        .or_else(|| entry.meta.as_ref().and_then(|meta| meta.n_ctx_train))
        .unwrap_or(ASSUMED_UNLOADED_CONTEXT);
    // Trust `/props` when present. Without it, assume tools for a model that
    // can't be probed yet (re-discovery corrects on load) but not for one whose
    // probe failed.
    let supports_tools = match props {
        Some(props) => props.supports_tools(),
        None => !entry.can_probe(),
    };
    let supports_images = props.is_some_and(Props::supports_images) || entry.supports_images_hint();
    let supports_thinking = props.is_some_and(Props::supports_thinking);

    llama_cpp::Model {
        name: entry.id.clone(),
        display_name: Some(display_name_for(&entry.id)),
        max_tokens,
        supports_tools,
        supports_images,
        supports_thinking,
        reasoning_efforts: props.and_then(Props::reasoning_efforts),
    }
}

fn effort_levels(levels: &[String]) -> Arc<[LanguageModelEffortLevel]> {
    levels
        .iter()
        .map(|level| LanguageModelEffortLevel {
            name: match level.parse::<ReasoningEffort>() {
                Ok(effort) => effort.label().into(),
                Err(_) => level.clone().into(),
            },
            value: level.clone().into(),
            // The server doesn't report which level its preset uses.
            is_default: false,
            supports_disabling_thinking: None,
        })
        .collect()
}

/// The top-level `reasoning_effort` to send, or `None` to inherit the server's preset.
fn reasoning_effort(
    efforts: Option<&ReasoningEfforts>,
    thinking_allowed: bool,
    selected_effort: Option<String>,
) -> Option<String> {
    if thinking_allowed {
        let efforts = efforts?;
        selected_effort.filter(|effort| efforts.levels.contains(effort))
    } else {
        // Clears any effort set by the server's preset, which some templates
        // reject while thinking is disabled. Unloaded models may have one too.
        let always_reasons = efforts.is_some_and(|efforts| efforts.can_disable == Some(false));
        (!always_reasons).then(|| "none".to_string())
    }
}

/// Friendly display name from a model id, which is often a `.gguf` file path.
fn display_name_for(id: &str) -> String {
    let base = id.rsplit(['/', '\\']).next().unwrap_or(id);
    base.trim_suffix(".gguf").to_string()
}

fn telemetry_id_for(id: &str) -> String {
    format!("{PROVIDER_ID}/{}", display_name_for(id))
}

impl LlamaCppLanguageModelProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let capability_cells: CapabilityCells = Arc::new(RwLock::new(HashMap::default()));
        let loading_progress: LoadingProgress = Arc::new(RwLock::new(HashMap::default()));
        let this = Self {
            http_client: http_client.clone(),
            capability_cells: capability_cells.clone(),
            loading_progress: loading_progress.clone(),
            request_limiters: ModelRateLimiters::default(),
            state: cx.new(|cx| {
                cx.observe_global::<SettingsStore>({
                    let mut last_settings = LlamaCppLanguageModelProvider::settings(cx).clone();
                    let mut last_disable_ai = crate::ai_disabled(cx);
                    move |this: &mut State, cx| {
                        let current_settings = LlamaCppLanguageModelProvider::settings(cx);
                        let settings_changed = current_settings != &last_settings;
                        if settings_changed {
                            let url_changed = last_settings.api_url != current_settings.api_url;
                            last_settings = current_settings.clone();
                            if url_changed {
                                let credentials_provider = this.credentials_provider.clone();
                                let api_url = Self::api_url(cx);
                                this.api_key_state.handle_url_change(
                                    api_url,
                                    |this| &mut this.api_key_state,
                                    credentials_provider,
                                    cx,
                                );
                                this.fetched_models.clear();
                                // Drop the event stream so it reconnects against
                                // the new URL (re-auth below restarts it).
                                this.model_event_task = None;
                                write_recover(&this.loading_progress).clear();
                                this.authenticate(cx).detach();
                            }
                            cx.notify();
                        }
                        let disable_ai = crate::ai_disabled(cx);
                        if disable_ai != last_disable_ai {
                            last_disable_ai = disable_ai;
                            this.restart_fetch_models_task(cx);
                        }
                    }
                })
                .detach();

                State {
                    http_client,
                    fetched_models: Default::default(),
                    fetch_model_task: None,
                    last_fetch_models_error: None,
                    model_event_task: None,
                    capability_cells,
                    loading_progress,
                    api_key_state: ApiKeyState::new(Self::api_url(cx), (*API_KEY_ENV_VAR).clone()),
                    credentials_provider,
                }
            }),
        };
        // Discover eagerly so a running server is picked up without opening settings.
        this.state
            .update(cx, |state, cx| state.restart_fetch_models_task(cx));
        this
    }

    fn settings(cx: &App) -> &LlamaCppSettings {
        &AllLanguageModelSettings::get_global(cx).llama_cpp
    }

    fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            LLAMA_CPP_API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }

    fn has_custom_url(cx: &App) -> bool {
        Self::settings(cx).api_url != LLAMA_CPP_API_URL
    }

    /// Every model this provider offers, keyed by id; see [`compute_effective_models`].
    fn llama_cpp_models(&self, cx: &App) -> HashMap<String, llama_cpp::Model> {
        compute_effective_models(
            &self.state.read(cx).fetched_models,
            LlamaCppLanguageModelProvider::settings(cx),
        )
    }

    /// The model's live capabilities, or `model`'s own if the map lacks it.
    fn capabilities(&self, model: &llama_cpp::Model) -> LiveCapabilities {
        read_recover(&self.capability_cells)
            .get(&model.name)
            .cloned()
            .unwrap_or_else(|| LiveCapabilities::of(model))
    }

    fn create_language_model(&self, model: &llama_cpp::Model) -> LanguageModel {
        let capabilities = self.capabilities(model);
        let display_name = model.display_name();
        let loading_label = read_recover(&self.loading_progress)
            .get(&model.name)
            .cloned();
        let name = match loading_label {
            // Surface load progress in the display name so it shows wherever the
            // model is named, without provider-agnostic UI changes. The agent
            // rebuilds the name on `ProviderStateChanged`, which our ticks emit.
            Some(label) => LanguageModelName::from(format!("{display_name} · {label}")),
            None => LanguageModelName::from(display_name.to_string()),
        };
        LanguageModel {
            prompt_compaction_strategy: PromptCompactionStrategy::PreserveRequestPrefix,
            supports_tools: capabilities.supports_tools,
            tool_choice_support: LanguageModelToolChoiceSupport {
                auto: capabilities.supports_tools,
                any: capabilities.supports_tools,
                none: capabilities.supports_tools,
            },
            supports_images: model.supports_images,
            supports_thinking: capabilities.supports_thinking,
            supports_disabling_thinking: capabilities
                .reasoning_efforts
                .as_ref()
                .is_none_or(|efforts| efforts.can_disable != Some(false)),
            supported_effort_levels: capabilities
                .reasoning_efforts
                .map(|efforts| effort_levels(&efforts.levels))
                .unwrap_or_default(),
            ..LanguageModel::new(
                LanguageModelId::from(model.name.clone()),
                name,
                PROVIDER_ID,
                PROVIDER_NAME,
                telemetry_id_for(&model.name),
                capabilities.max_tokens,
            )
        }
    }

    /// The current configuration of `model` and its live capabilities, if
    /// this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<(llama_cpp::Model, LiveCapabilities), LanguageModelCompletionError> {
        let config = self
            .llama_cpp_models(cx)
            .remove(model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))?;
        let capabilities = self.capabilities(&config);
        Ok((config, capabilities))
    }

    fn stream_llama_cpp_request(
        &self,
        request: llama_cpp::ChatCompletionRequest,
        request_limiter: &RateLimiter,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<futures::stream::BoxStream<'static, Result<llama_cpp::ResponseStreamEvent>>>,
    > {
        let http_client = self.http_client.clone();
        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, cx| {
            let api_url = LlamaCppLanguageModelProvider::api_url(cx);
            let extra_headers = LlamaCppLanguageModelProvider::settings(cx)
                .custom_headers
                .clone();
            (state.api_key_state.key(&api_url), api_url, extra_headers)
        });

        let future = request_limiter.stream(async move {
            let stream = stream_chat_completion(
                http_client.as_ref(),
                &api_url,
                api_key.as_deref(),
                request,
                &extra_headers,
            )
            .await?;
            Ok(stream)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }
}

impl LanguageModelProviderState for LlamaCppLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for LlamaCppLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiLlamaCpp)
    }

    fn default_model(&self, _: &App) -> Option<LanguageModel> {
        // No default model: in router mode it could trigger an expensive load of
        // an unloaded model on a constrained machine.
        None
    }

    fn default_fast_model(&self, _: &App) -> Option<LanguageModel> {
        // See explanation for default_model.
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        let effective = self.llama_cpp_models(cx);

        // Refresh the shared capability map so open conversations pick up settings changes.
        sync_capability_cells(&self.capability_cells, &effective);
        let mut models = effective
            .values()
            .map(|model| self.create_language_model(model))
            .collect::<Vec<_>>();
        models.sort_by_key(|model| model.name());
        models
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn refresh_models(&self, cx: &mut App) {
        self.state
            .update(cx, |state, cx| state.restart_fetch_models_task(cx));
    }

    fn settings_view(&self, _cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.clone();
        Some(ProviderSettingsView::SubPage(
            SubPageProviderSettings::new(move |window, cx| {
                cx.new(|cx| ConfigurationView::new(state.clone(), window, cx))
                    .into()
            })
            .description(InlineDescription::Text(
                "Run local models on your machine with LlamaCpp.".into(),
            )),
        ))
    }
}

impl LanguageModelClient for LlamaCppLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let (config, capabilities) = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let request = match build_llama_cpp_request(
            &config.name,
            config.supports_images,
            capabilities,
            request,
        ) {
            Ok(request) => request,
            Err(error) => return async move { Err(error.into()) }.boxed(),
        };
        let completions = self.stream_llama_cpp_request(request, &request_limiter, cx);
        async move {
            let mapper = ChatCompletionEventMapper::new();
            Ok(mapper.map_stream(completions.await?).boxed())
        }
        .boxed()
    }
}

fn build_llama_cpp_request(
    model_name: &str,
    supports_images: bool,
    capabilities: LiveCapabilities,
    request: LanguageModelRequest,
) -> Result<llama_cpp::ChatCompletionRequest> {
    if request.contains_custom_tool_input() {
        anyhow::bail!("llama.cpp does not support custom tools");
    }

    let supports_tools = capabilities.supports_tools;
    let supports_thinking = capabilities.supports_thinking;
    let mut messages = Vec::new();

    for message in request.messages {
        let mut reasoning_content: Option<String> = None;
        for content in message.content {
            match content {
                MessageContent::Text(text) => add_message_content_part(
                    llama_cpp::MessagePart::Text { text },
                    message.role,
                    &mut messages,
                    if supports_thinking && message.role == Role::Assistant {
                        reasoning_content.take()
                    } else {
                        None
                    },
                ),
                MessageContent::Thinking { text, .. } => {
                    if supports_thinking && message.role == Role::Assistant && !text.is_empty() {
                        reasoning_content.get_or_insert_default().push_str(&text);
                    }
                }
                MessageContent::RedactedThinking(_) => {}
                MessageContent::Compaction(_)
                | MessageContent::ToolSet(_)
                | MessageContent::ReasoningEffort { .. } => {}
                MessageContent::Image(image) => {
                    if supports_images {
                        add_message_content_part(
                            llama_cpp::MessagePart::Image {
                                image_url: llama_cpp::ImageUrl {
                                    url: image.to_base64_url(),
                                    detail: None,
                                },
                            },
                            message.role,
                            &mut messages,
                            if supports_thinking && message.role == Role::Assistant {
                                reasoning_content.take()
                            } else {
                                None
                            },
                        );
                    }
                }
                MessageContent::ToolUse(tool_use) => {
                    let input = tool_use.input.as_json().ok_or_else(|| {
                        anyhow::anyhow!("llama.cpp does not support custom tool calls")
                    })?;
                    let tool_call = llama_cpp::ToolCall {
                        id: tool_use.id.to_string(),
                        content: llama_cpp::ToolCallContent::Function {
                            function: llama_cpp::FunctionContent {
                                name: tool_use.name.to_string(),
                                arguments: serde_json::to_string(input).unwrap_or_default(),
                            },
                        },
                    };

                    if let Some(llama_cpp::ChatMessage::Assistant {
                        tool_calls,
                        reasoning_content: message_reasoning_content,
                        ..
                    }) = messages.last_mut()
                    {
                        append_reasoning_content(
                            message_reasoning_content,
                            reasoning_content.take(),
                        );
                        tool_calls.push(tool_call);
                    } else {
                        messages.push(llama_cpp::ChatMessage::Assistant {
                            content: None,
                            reasoning_content: reasoning_content.take(),
                            tool_calls: vec![tool_call],
                        });
                    }
                }
                MessageContent::ToolResult(tool_result) => {
                    let content: Vec<llama_cpp::MessagePart> = tool_result
                        .content
                        .iter()
                        .filter_map(|part| match part {
                            LanguageModelToolResultContent::Text(text) => {
                                Some(llama_cpp::MessagePart::Text {
                                    text: text.to_string(),
                                })
                            }
                            LanguageModelToolResultContent::Image(image) => {
                                if supports_images {
                                    Some(llama_cpp::MessagePart::Image {
                                        image_url: llama_cpp::ImageUrl {
                                            url: image.to_base64_url(),
                                            detail: None,
                                        },
                                    })
                                } else {
                                    None
                                }
                            }
                        })
                        .collect();

                    messages.push(llama_cpp::ChatMessage::Tool {
                        content: content.into(),
                        tool_call_id: tool_result.tool_use_id.to_string(),
                    });
                }
            }
        }
    }

    let tools: Vec<llama_cpp::ToolDefinition> = if supports_tools {
        request
            .tools
            .into_iter()
            .map(|tool| {
                let input_schema = match tool.input {
                    language_model::LanguageModelRequestToolInput::Function {
                        input_schema,
                        ..
                    } => input_schema,
                    language_model::LanguageModelRequestToolInput::Custom { .. } => {
                        return Err(anyhow::anyhow!("llama.cpp does not support custom tools"));
                    }
                };
                Ok(llama_cpp::ToolDefinition::Function {
                    function: llama_cpp::FunctionDefinition {
                        name: tool.name,
                        description: Some(tool.description),
                        parameters: Some(input_schema),
                    },
                })
            })
            .collect::<Result<_>>()?
    } else {
        Vec::new()
    };
    // Only send `tool_choice` with actual tools; some OpenAI-compatible servers
    // reject it otherwise.
    let tool_choice = if tools.is_empty() {
        None
    } else {
        request.tool_choice.map(|choice| match choice {
            LanguageModelToolChoice::Auto => llama_cpp::ToolChoice::Auto,
            LanguageModelToolChoice::Any => llama_cpp::ToolChoice::Required,
            LanguageModelToolChoice::None => llama_cpp::ToolChoice::None,
        })
    };

    Ok(llama_cpp::ChatCompletionRequest {
        model: model_name.to_string(),
        messages,
        stream: true,
        // Without an explicit limit, preserve the server's `n_predict` default.
        max_tokens: request.max_output_tokens.map(i32::try_from).transpose()?,
        stop: if request.stop.is_empty() {
            None
        } else {
            Some(request.stop)
        },
        // llama.cpp models often ship recommended sampler settings, so override
        // temperature only when the request sets one.
        temperature: request.temperature,
        tools,
        tool_choice,
        stream_options: Some(llama_cpp::StreamOptions {
            include_usage: true,
        }),
        // The first request can load a router model before we know its thinking capabilities.
        chat_template_kwargs: Some(llama_cpp::ChatTemplateKwargs {
            enable_thinking: request.thinking_allowed,
        }),
        reasoning_effort: reasoning_effort(
            capabilities.reasoning_efforts.as_ref(),
            request.thinking_allowed,
            request.thinking_effort,
        ),
    })
}

fn add_message_content_part(
    new_part: llama_cpp::MessagePart,
    role: Role,
    messages: &mut Vec<llama_cpp::ChatMessage>,
    reasoning_content: Option<String>,
) {
    match (role, messages.last_mut()) {
        (Role::User, Some(llama_cpp::ChatMessage::User { content }))
        | (Role::System, Some(llama_cpp::ChatMessage::System { content })) => {
            content.push_part(new_part);
        }
        (
            Role::Assistant,
            Some(llama_cpp::ChatMessage::Assistant {
                content: Some(content),
                reasoning_content: message_reasoning_content,
                ..
            }),
        ) => {
            append_reasoning_content(message_reasoning_content, reasoning_content);
            content.push_part(new_part);
        }
        _ => {
            messages.push(match role {
                Role::User => llama_cpp::ChatMessage::User {
                    content: llama_cpp::MessageContent::from(vec![new_part]),
                },
                Role::Assistant => llama_cpp::ChatMessage::Assistant {
                    content: Some(llama_cpp::MessageContent::from(vec![new_part])),
                    reasoning_content,
                    tool_calls: Vec::new(),
                },
                Role::System => llama_cpp::ChatMessage::System {
                    content: llama_cpp::MessageContent::from(vec![new_part]),
                },
            });
        }
    }
}

fn append_reasoning_content(target: &mut Option<String>, content: Option<String>) {
    let Some(content) = content else {
        return;
    };
    if content.is_empty() {
        return;
    }
    target.get_or_insert_default().push_str(&content);
}

fn merge_settings_into_models(
    models: &mut HashMap<String, llama_cpp::Model>,
    available_models: &[AvailableModel],
    context_window: Option<u64>,
) {
    for setting_model in available_models {
        let model = models
            .entry(setting_model.name.clone())
            .or_insert_with(|| llama_cpp::Model {
                name: setting_model.name.clone(),
                ..Default::default()
            });
        model.max_tokens = context_window.unwrap_or(setting_model.max_tokens);
        if setting_model.display_name.is_some() {
            model.display_name = setting_model.display_name.clone();
        }
        if let Some(supports_tools) = setting_model.supports_tools {
            model.supports_tools = supports_tools;
        }
        if let Some(supports_images) = setting_model.supports_images {
            model.supports_images = supports_images;
        }
        if model.reasoning_efforts.is_none()
            && let Some(levels) = &setting_model.reasoning_effort_levels
            && let Some(efforts) = ReasoningEfforts::new(levels, None)
        {
            model.reasoning_efforts = Some(efforts);
            model.supports_thinking = true;
        }
        if let Some(supports_thinking) = setting_model.supports_thinking {
            model.supports_thinking = supports_thinking;
        }
        if !model.supports_thinking {
            model.reasoning_efforts = None;
        }
    }
}

struct ConfigurationView {
    api_key_editor: Entity<InputField>,
    api_url_editor: Entity<InputField>,
    context_window_editor: Entity<InputField>,
    state: Entity<State>,
}

impl ConfigurationView {
    pub fn new(state: Entity<State>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let api_key_editor = cx.new(|cx| InputField::new(window, cx, "sk-...").label("API key"));

        let api_url_editor = cx.new(|cx| {
            let input = InputField::new(window, cx, LLAMA_CPP_API_URL).label("API URL");
            input.set_text(&LlamaCppLanguageModelProvider::api_url(cx), window, cx);
            input
        });

        let context_window_editor = cx.new(|cx| {
            let input = InputField::new(window, cx, "8192").label("Context Window");
            if let Some(context_window) = LlamaCppLanguageModelProvider::settings(cx).context_window
            {
                input.set_text(&context_window.to_string(), window, cx);
            }
            input
        });

        cx.observe(&state, |_, _, cx| {
            cx.notify();
        })
        .detach();

        Self {
            api_key_editor,
            api_url_editor,
            context_window_editor,
            state,
        }
    }

    fn retry_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let has_api_url = LlamaCppLanguageModelProvider::has_custom_url(cx);
        let has_api_key = self
            .state
            .read_with(cx, |state, _| state.api_key_state.has_key());
        if !has_api_url {
            self.save_api_url(cx);
        }
        if !has_api_key {
            self.save_api_key(&Default::default(), window, cx);
        }

        self.state.update(cx, |state, cx| {
            state.restart_fetch_models_task(cx);
        });
    }

    fn save_api_key(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let api_key = self.api_key_editor.read(cx).text(cx).trim().to_string();
        if api_key.is_empty() {
            return;
        }

        // A URL change can cause the editor to be shown again.
        self.api_key_editor
            .update(cx, |input, cx| input.set_text("", window, cx));

        let state = self.state.clone();
        cx.spawn_in(window, async move |_, cx| {
            state
                .update(cx, |state, cx| state.set_api_key(Some(api_key), cx))
                .await
        })
        .detach_and_log_err(cx);
    }

    fn reset_api_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.api_key_editor
            .update(cx, |input, cx| input.set_text("", window, cx));

        let state = self.state.clone();
        cx.spawn_in(window, async move |_, cx| {
            state
                .update(cx, |state, cx| state.set_api_key(None, cx))
                .await
        })
        .detach_and_log_err(cx);

        cx.notify();
    }

    fn save_api_url(&self, cx: &mut Context<Self>) {
        let api_url = self.api_url_editor.read(cx).text(cx).trim().to_string();
        let current_url = LlamaCppLanguageModelProvider::api_url(cx);
        if !api_url.is_empty() && &api_url != &current_url {
            let fs = <dyn Fs>::global(cx);
            update_settings_file(fs, cx, move |settings, _| {
                settings
                    .language_models
                    .get_or_insert_default()
                    .llama_cpp
                    .get_or_insert_default()
                    .api_url = Some(api_url);
            });
        }
    }

    fn reset_api_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.api_url_editor
            .update(cx, |input, cx| input.set_text("", window, cx));
        let fs = <dyn Fs>::global(cx);
        update_settings_file(fs, cx, |settings, _cx| {
            if let Some(settings) = settings
                .language_models
                .as_mut()
                .and_then(|models| models.llama_cpp.as_mut())
            {
                settings.api_url = Some(LLAMA_CPP_API_URL.into());
            }
        });
        cx.notify();
    }

    fn save_context_window(&mut self, cx: &mut Context<Self>) {
        let context_window_str = self
            .context_window_editor
            .read(cx)
            .text(cx)
            .trim()
            .to_string();
        let current_context_window = LlamaCppLanguageModelProvider::settings(cx).context_window;

        if let Ok(context_window) = context_window_str.parse::<u64>() {
            if Some(context_window) != current_context_window {
                let fs = <dyn Fs>::global(cx);
                update_settings_file(fs, cx, move |settings, _| {
                    settings
                        .language_models
                        .get_or_insert_default()
                        .llama_cpp
                        .get_or_insert_default()
                        .context_window = Some(context_window);
                });
            }
        } else if context_window_str.is_empty() && current_context_window.is_some() {
            let fs = <dyn Fs>::global(cx);
            update_settings_file(fs, cx, move |settings, _| {
                settings
                    .language_models
                    .get_or_insert_default()
                    .llama_cpp
                    .get_or_insert_default()
                    .context_window = None;
            });
        }
    }

    fn reset_context_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.context_window_editor
            .update(cx, |input, cx| input.set_text("", window, cx));
        let fs = <dyn Fs>::global(cx);
        update_settings_file(fs, cx, |settings, _cx| {
            if let Some(settings) = settings
                .language_models
                .as_mut()
                .and_then(|models| models.llama_cpp.as_mut())
            {
                settings.context_window = None;
            }
        });
        cx.notify();
    }

    fn render_instructions(cx: &App) -> Div {
        v_flex()
            .gap_2()
            .child(
                Label::new(
                    "Run open models locally with llama.cpp's built-in server, or connect to a \
                remote llama.cpp server.",
                )
                .color(Color::Muted),
            )
            .child(Label::new("To use a local llama.cpp server:").color(Color::Muted))
            .child(
                List::new()
                    .child(
                        ListBulletItem::new("")
                            .child(Label::new("Install llama.cpp from").color(Color::Muted))
                            .child(ButtonLink::new("llama.app", LLAMA_CPP_DOWNLOAD_URL)),
                    )
                    .child(
                        ListBulletItem::new("")
                            .child(
                                Label::new("Start the server in router mode:").color(Color::Muted),
                            )
                            .child(Label::new("llama serve").inline_code(cx)),
                    )
                    .child(
                        ListBulletItem::new(
                            "Click 'Connect' below to start using llama.cpp in Zed",
                        )
                        .label_color(Color::Muted),
                    ),
            )
            .child(
                Label::new(
                    "Alternatively, you can connect to a remote llama.cpp server by specifying its \
                URL and API key (set with --api-key, may not be required):",
                )
                .color(Color::Muted),
            )
    }

    fn render_api_key_editor(&self, cx: &Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let env_var_set = state.api_key_state.is_from_env_var();
        let configured_card_label = if env_var_set {
            format!("API key set in {API_KEY_ENV_VAR_NAME} environment variable.")
        } else {
            "API key configured".to_string()
        };

        let api_key_control = if !state.api_key_state.has_key() {
            self.api_key_editor.clone().into_any_element()
        } else {
            ConfiguredApiCard::new("llama-cpp-reset-key", configured_card_label)
                .disabled(env_var_set)
                .on_click(cx.listener(|this, _, window, cx| this.reset_api_key(window, cx)))
                .when(env_var_set, |this| {
                    this.tooltip_label(format!(
                        "To reset your API key, unset the {API_KEY_ENV_VAR_NAME} environment variable."
                    ))
                })
                .into_any_element()
        };

        v_flex()
            .on_action(cx.listener(Self::save_api_key))
            .child(api_key_control)
            .gap_1p5()
            .mb_2()
            .child(
                Label::new(format!(
                    "You can also set the {API_KEY_ENV_VAR_NAME} environment variable and restart Zed."
                ))
                .size(LabelSize::Small)
                .color(Color::Muted),
            )
    }

    fn render_context_window_editor(&self, cx: &Context<Self>) -> Div {
        let settings = LlamaCppLanguageModelProvider::settings(cx);
        let custom_context_window_set = settings.context_window.is_some();

        if custom_context_window_set {
            h_flex()
                .p_1()
                .justify_between()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().background.opacity(0.5))
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(IconName::Check).color(Color::Success))
                        .child(Label::new(format!(
                            "Context Window: {}",
                            settings.context_window.unwrap_or_default()
                        ))),
                )
                .child(
                    Button::new("reset-context-window", "Reset")
                        .style(ButtonStyle::Outlined)
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Undo).size(IconSize::Small))
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.reset_context_window(window, cx)
                            }),
                        ),
                )
        } else {
            v_flex()
                .on_action(
                    cx.listener(|this, _: &menu::Confirm, _window, cx| {
                        this.save_context_window(cx)
                    }),
                )
                .child(self.context_window_editor.clone())
                .gap_1p5()
                .child(
                    Label::new("Default: Discovered from the server")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
        }
    }

    fn render_api_url_editor(&self, cx: &Context<Self>) -> Div {
        let api_url = LlamaCppLanguageModelProvider::api_url(cx);
        let custom_api_url_set = api_url != LLAMA_CPP_API_URL;

        if custom_api_url_set {
            h_flex()
                .p_1()
                .justify_between()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().background.opacity(0.5))
                .child(
                    h_flex()
                        .gap_1()
                        .child(Icon::new(IconName::Check).color(Color::Success))
                        .child(Label::new(api_url)),
                )
                .child(
                    Button::new("reset-api-url", "Reset API URL")
                        .style(ButtonStyle::Outlined)
                        .label_size(LabelSize::Small)
                        .start_icon(Icon::new(IconName::Undo).size(IconSize::Small))
                        .on_click(
                            cx.listener(|this, _, window, cx| this.reset_api_url(window, cx)),
                        ),
                )
        } else {
            v_flex()
                .on_action(cx.listener(|this, _: &menu::Confirm, _window, cx| {
                    this.save_api_url(cx);
                    cx.notify();
                }))
                .gap_1p5()
                .child(self.api_url_editor.clone())
        }
    }
}

impl Render for ConfigurationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_authenticated = self.state.read(cx).is_authenticated();

        v_flex()
            .gap_2()
            .child(Headline::new("llama.cpp").size(HeadlineSize::Small))
            .child(Self::render_instructions(cx))
            .child(self.render_api_url_editor(cx))
            .child(self.render_context_window_editor(cx))
            .child(self.render_api_key_editor(cx))
            .child(Divider::horizontal())
            .child(
                h_flex()
                    .pt_2()
                    .w_full()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .map(|this| {
                                if is_authenticated {
                                    this.child(
                                        Button::new("llama-cpp-webui", "Open WebUI")
                                            .style(ButtonStyle::OutlinedGhost)
                                            .size(ButtonSize::Medium)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .on_click(move |_, _, cx| {
                                                let url =
                                                    LlamaCppLanguageModelProvider::api_url(cx);
                                                cx.open_url(&url);
                                            })
                                            .into_any_element(),
                                    )
                                    .child(
                                        Button::new("llama-cpp-site", "llama.cpp")
                                            .style(ButtonStyle::OutlinedGhost)
                                            .size(ButtonSize::Medium)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .on_click(move |_, _, cx| {
                                                cx.open_url(LLAMA_CPP_DOWNLOAD_URL)
                                            })
                                            .into_any_element(),
                                    )
                                } else {
                                    this.child(
                                        Button::new("download_llama_cpp_button", "Get llama.cpp")
                                            .style(ButtonStyle::OutlinedGhost)
                                            .size(ButtonSize::Medium)
                                            .end_icon(
                                                Icon::new(IconName::ArrowUpRight)
                                                    .size(IconSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                            .on_click(move |_, _, cx| {
                                                cx.open_url(LLAMA_CPP_DOWNLOAD_URL)
                                            })
                                            .into_any_element(),
                                    )
                                }
                            })
                            .child(
                                Button::new("view-models", "Browse GGUF Models")
                                    .style(ButtonStyle::OutlinedGhost)
                                    .size(ButtonSize::Medium)
                                    .end_icon(
                                        Icon::new(IconName::ArrowUpRight)
                                            .size(IconSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .on_click(move |_, _, cx| cx.open_url(LLAMA_CPP_MODELS_URL)),
                            ),
                    )
                    .map(|this| {
                        if is_authenticated {
                            this.child(
                                ButtonLike::new("connected")
                                    .size(ButtonSize::Medium)
                                    .child(
                                        h_flex()
                                            .gap_1()
                                            .child(Icon::new(IconName::Check).color(Color::Success))
                                            .child(Label::new("Connected")),
                                    )
                                    .child(
                                        IconButton::new("refresh-models", IconName::RotateCcw)
                                            .icon_size(IconSize::Small)
                                            .tooltip(Tooltip::text("Refresh Models"))
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.state.update(cx, |state, _| {
                                                    state.fetched_models.clear();
                                                });
                                                this.retry_connection(window, cx);
                                            })),
                                    ),
                            )
                        } else {
                            this.child(
                                Button::new("retry_llama_cpp_models", "Connect")
                                    .style(ButtonStyle::Outlined)
                                    .size(ButtonSize::Medium)
                                    .start_icon(
                                        Icon::new(IconName::PlayOutlined).size(IconSize::XSmall),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.retry_connection(window, cx)
                                    })),
                            )
                        }
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use credentials_provider::test_support::FakeCredentialsProvider;
    use gpui::TestAppContext;
    use http_client::FakeHttpClient;
    use language_model::{LanguageModelRegistry, LanguageModelToolUse};
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn entry(id: &str, n_ctx: Option<u64>, n_ctx_train: Option<u64>) -> ModelEntry {
        ModelEntry {
            id: id.to_string(),
            meta: Some(llama_cpp::ModelMeta { n_ctx, n_ctx_train }),
            architecture: None,
            status: None,
        }
    }

    #[test]
    fn display_name_strips_path_and_extension() {
        assert_eq!(
            display_name_for("../models/Qwen2.5-Coder-7B-Instruct-Q4_K_M.gguf"),
            "Qwen2.5-Coder-7B-Instruct-Q4_K_M"
        );
        assert_eq!(display_name_for("my-alias"), "my-alias");
    }

    #[test]
    fn telemetry_id_strips_local_model_paths() {
        assert_eq!(
            telemetry_id_for("/Users/alice/models/Qwen2.5-Coder-7B-Instruct-Q4_K_M.gguf"),
            "llama.cpp/Qwen2.5-Coder-7B-Instruct-Q4_K_M"
        );
        assert_eq!(
            telemetry_id_for(r"C:\Users\alice\models\Qwen2.5-Coder-7B-Instruct-Q4_K_M.gguf"),
            "llama.cpp/Qwen2.5-Coder-7B-Instruct-Q4_K_M"
        );
        assert_eq!(telemetry_id_for("my-alias"), "llama.cpp/my-alias");
    }

    #[test]
    fn model_uses_props_then_meta_for_context() {
        let props = Props {
            default_generation_settings: Some(llama_cpp::GenerationSettings { n_ctx: Some(8192) }),
            modalities: Some(llama_cpp::Modalities { vision: true }),
            chat_template_caps: Some(llama_cpp::ChatTemplateCaps {
                supports_tool_calls: true,
                supports_preserve_reasoning: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        // /props wins when present.
        let model = model_from_entry(&entry("m", Some(4096), Some(131072)), Some(&props));
        assert_eq!(model.max_tokens, 8192);
        assert!(model.supports_tools);
        assert!(model.supports_images);
        assert!(model.supports_thinking);

        // Unprobed: falls back to the listing's runtime context, then trained
        // context. Tools are assumed supported until the model loads.
        let model = model_from_entry(&entry("m", Some(4096), Some(131072)), None);
        assert_eq!(model.max_tokens, 4096);
        assert!(model.supports_tools);
        assert!(!model.supports_thinking);

        let model = model_from_entry(&entry("m", None, Some(131072)), None);
        assert_eq!(model.max_tokens, 131072);

        // Nothing reported -> the optimistic unloaded-context assumption.
        let model = model_from_entry(&entry("m", None, None), None);
        assert_eq!(model.max_tokens, ASSUMED_UNLOADED_CONTEXT);
        assert!(model.supports_tools);
    }

    #[test]
    fn router_entry_detects_vision_from_modalities() {
        let router_entry = ModelEntry {
            id: "vlm".to_string(),
            meta: None,
            architecture: Some(llama_cpp::Architecture {
                input_modalities: vec!["text".to_string(), "image".to_string()],
            }),
            status: Some(llama_cpp::ModelStatus {
                value: "unloaded".to_string(),
            }),
        };
        let model = model_from_entry(&router_entry, None);
        assert!(model.supports_images);
        // Unprobed router models optimistically advertise tools until loaded.
        assert!(model.supports_tools);
    }

    #[test]
    fn unprobed_router_model_assumes_tools_only_until_loaded() {
        for (status, supports_tools) in [
            ("unloaded", true),
            ("loading", true),
            ("loaded", false),
            ("sleeping", false),
        ] {
            let router_entry = ModelEntry {
                status: Some(llama_cpp::ModelStatus {
                    value: status.to_string(),
                }),
                ..entry("m", None, None)
            };
            let model = model_from_entry(&router_entry, None);
            assert_eq!(model.supports_tools, supports_tools, "{status}");
        }
    }

    #[test]
    fn settings_override_capabilities_and_context() {
        let mut models: HashMap<String, llama_cpp::Model> = HashMap::default();
        models.insert(
            "qwen".to_string(),
            llama_cpp::Model {
                name: "qwen".to_string(),
                max_tokens: 8192,
                ..Default::default()
            },
        );

        let available = vec![AvailableModel {
            name: "qwen".to_string(),
            display_name: Some("Qwen Coder".to_string()),
            max_tokens: 16384,
            supports_tools: Some(true),
            supports_images: None,
            supports_thinking: Some(true),
            reasoning_effort_levels: None,
        }];

        merge_settings_into_models(&mut models, &available, None);

        let model = models.get("qwen").unwrap();
        assert_eq!(model.display_name.as_deref(), Some("Qwen Coder"));
        assert_eq!(model.max_tokens, 16384);
        assert!(model.supports_tools);
        assert!(model.supports_thinking);
        // Unspecified capability keeps the discovered value.
        assert!(!model.supports_images);
    }

    #[test]
    fn settings_override_reasoning_efforts() {
        let efforts = |levels: &[&str], can_disable| {
            Some(ReasoningEfforts {
                levels: levels.iter().map(ToString::to_string).collect(),
                can_disable,
            })
        };
        let reported = || efforts(&["low", "high"], Some(false));
        let discovered = |reasoning_efforts: Option<ReasoningEfforts>| {
            Some(llama_cpp::Model {
                name: "m".to_string(),
                supports_thinking: reasoning_efforts.is_some(),
                reasoning_efforts,
                ..Default::default()
            })
        };
        let medium: Option<&[&str]> = Some(&["none", "medium"]);
        let unusable: Option<&[&str]> = Some(&["none", ""]);
        let configured = || efforts(&["medium"], None);

        // (discovered model, `supports_thinking`, `reasoning_effort_levels`,
        //  expected thinking support, expected efforts)
        let cases = [
            (discovered(reported()), None, None, true, reported()),
            (discovered(reported()), None, medium, true, reported()),
            (discovered(reported()), Some(false), None, false, None),
            (discovered(None), None, None, false, None),
            (discovered(None), None, medium, true, configured()),
            (discovered(None), None, unusable, false, None),
            (discovered(None), Some(false), medium, false, None),
            (None, None, None, false, None),
            (None, None, medium, true, configured()),
            (None, Some(true), None, true, None),
            (None, Some(false), medium, false, None),
        ];

        for (discovered, supports_thinking, levels, expected_thinking, expected_efforts) in cases {
            let case = format!("{discovered:?}, {supports_thinking:?}, {levels:?}");
            let settings = LlamaCppSettings {
                auto_discover: true,
                available_models: vec![AvailableModel {
                    name: "m".to_string(),
                    display_name: None,
                    max_tokens: 8192,
                    supports_tools: None,
                    supports_images: None,
                    supports_thinking,
                    reasoning_effort_levels: levels
                        .map(|levels| levels.iter().map(ToString::to_string).collect()),
                }],
                ..Default::default()
            };
            let models = compute_effective_models(discovered.as_slice(), &settings);
            let model = models.get("m").unwrap();
            assert_eq!(model.supports_thinking, expected_thinking, "{case}");
            assert_eq!(model.reasoning_efforts, expected_efforts, "{case}");
        }
    }

    #[test]
    fn capability_cells_update_when_a_model_loads() {
        let cells: CapabilityCells = Arc::new(RwLock::new(HashMap::default()));
        let settings = LlamaCppSettings {
            auto_discover: true,
            ..Default::default()
        };

        // Cold: the optimistic unloaded-context assumption.
        let cold = vec![llama_cpp::Model {
            name: "m".to_string(),
            max_tokens: ASSUMED_UNLOADED_CONTEXT,
            supports_tools: true,
            ..Default::default()
        }];
        sync_capability_cells(&cells, &compute_effective_models(&cold, &settings));
        assert_eq!(
            cells.read().unwrap().get("m").unwrap().max_tokens,
            ASSUMED_UNLOADED_CONTEXT
        );

        // The model loads and reports its real context. The shared map must
        // reflect the new value so a model reading it by name (an open
        // conversation) is no longer stuck on the cold-start assumption.
        let loaded = vec![llama_cpp::Model {
            name: "m".to_string(),
            max_tokens: 262_144,
            supports_tools: true,
            supports_thinking: true,
            ..Default::default()
        }];
        sync_capability_cells(&cells, &compute_effective_models(&loaded, &settings));
        assert_eq!(cells.read().unwrap().get("m").unwrap().max_tokens, 262_144);
        assert!(cells.read().unwrap().get("m").unwrap().supports_thinking);
    }

    #[test]
    fn request_preserves_assistant_thinking_when_supported() {
        let request = build_llama_cpp_request(
            "test-model",
            false,
            LiveCapabilities {
                max_tokens: 8192,
                supports_tools: false,
                supports_thinking: true,
                reasoning_efforts: None,
            },
            LanguageModelRequest {
                max_output_tokens: Some(1024),
                messages: vec![language_model::LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Thinking {
                            text: "reasoning".to_string(),
                            signature: None,
                        },
                        MessageContent::Text("answer".to_string()),
                    ],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(serde_json::to_value(&request).unwrap()["max_tokens"], 1024);
        assert_eq!(request.messages.len(), 1);
        match &request.messages[0] {
            llama_cpp::ChatMessage::Assistant {
                content: Some(llama_cpp::MessageContent::Plain(content)),
                reasoning_content: Some(reasoning_content),
                tool_calls,
            } => {
                assert_eq!(content, "answer");
                assert_eq!(reasoning_content, "reasoning");
                assert!(tool_calls.is_empty());
            }
            message => panic!("unexpected message: {message:?}"),
        }
    }

    #[test]
    fn request_skips_assistant_thinking_when_unsupported() {
        let request = build_llama_cpp_request(
            "test-model",
            false,
            LiveCapabilities {
                max_tokens: 8192,
                supports_tools: false,
                supports_thinking: false,
                reasoning_efforts: None,
            },
            LanguageModelRequest {
                messages: vec![language_model::LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Thinking {
                            text: "reasoning".to_string(),
                            signature: None,
                        },
                        MessageContent::RedactedThinking("encrypted".to_string()),
                        MessageContent::Text("answer".to_string()),
                    ],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();

        assert!(
            serde_json::to_value(&request)
                .unwrap()
                .get("max_tokens")
                .is_none()
        );
        assert_eq!(request.messages.len(), 1);
        match &request.messages[0] {
            llama_cpp::ChatMessage::Assistant {
                content: Some(llama_cpp::MessageContent::Plain(content)),
                reasoning_content,
                tool_calls,
            } => {
                assert_eq!(content, "answer");
                assert!(reasoning_content.is_none());
                assert!(tool_calls.is_empty());
            }
            message => panic!("unexpected message: {message:?}"),
        }
    }

    #[test]
    fn request_sets_enable_thinking_from_thinking_allowed() {
        let chat_template_kwargs = |supports_thinking, thinking_allowed| {
            let request = build_llama_cpp_request(
                "test-model",
                false,
                LiveCapabilities {
                    max_tokens: 8192,
                    supports_tools: false,
                    supports_thinking,
                    reasoning_efforts: None,
                },
                LanguageModelRequest {
                    thinking_allowed,
                    ..Default::default()
                },
            )
            .unwrap();
            serde_json::to_value(&request)
                .unwrap()
                .get("chat_template_kwargs")
                .cloned()
        };

        for supports_thinking in [false, true] {
            assert_eq!(
                chat_template_kwargs(supports_thinking, false),
                Some(serde_json::json!({ "enable_thinking": false }))
            );
            assert_eq!(
                chat_template_kwargs(supports_thinking, true),
                Some(serde_json::json!({ "enable_thinking": true }))
            );
        }
    }

    #[test]
    fn request_sets_reasoning_effort_from_discovered_levels() {
        let efforts = |can_disable| {
            Some(ReasoningEfforts {
                levels: vec!["low".to_string(), "xhigh".to_string()],
                can_disable,
            })
        };
        // (efforts, thinking allowed, selected effort, expected `reasoning_effort`)
        let cases = [
            (efforts(Some(true)), true, Some("low"), Some("low")),
            (efforts(Some(true)), true, Some("xhigh"), Some("xhigh")),
            (efforts(Some(true)), true, None, None),
            (efforts(Some(true)), true, Some("medium"), None),
            (efforts(Some(true)), false, None, Some("none")),
            (efforts(Some(true)), false, Some("xhigh"), Some("none")),
            (efforts(Some(false)), true, Some("low"), Some("low")),
            // The server would turn `none` into the template's default effort.
            (efforts(Some(false)), false, Some("low"), None),
            (efforts(None), true, Some("low"), Some("low")),
            (efforts(None), false, Some("low"), Some("none")),
            (None, true, Some("xhigh"), None),
            // An unloaded router model's preset may set an effort.
            (None, false, None, Some("none")),
            (None, false, Some("xhigh"), Some("none")),
        ];

        for (reasoning_efforts, thinking_allowed, selected_effort, expected_effort) in cases {
            let case = format!("{reasoning_efforts:?}, {thinking_allowed}, {selected_effort:?}");
            let request = build_llama_cpp_request(
                "test-model",
                false,
                LiveCapabilities {
                    max_tokens: 8192,
                    supports_tools: false,
                    supports_thinking: reasoning_efforts.is_some(),
                    reasoning_efforts,
                },
                LanguageModelRequest {
                    thinking_allowed,
                    thinking_effort: selected_effort.map(ToString::to_string),
                    ..Default::default()
                },
            )
            .unwrap();

            let mut expected = serde_json::json!({
                "model": "test-model",
                "messages": [],
                "stream": true,
                "stream_options": { "include_usage": true },
                "chat_template_kwargs": { "enable_thinking": thinking_allowed }
            });
            if let Some(expected_effort) = expected_effort {
                expected["reasoning_effort"] = expected_effort.into();
            }
            assert_eq!(serde_json::to_value(&request).unwrap(), expected, "{case}");
        }
    }

    #[test]
    fn request_preserves_thinking_for_assistant_tool_calls_when_supported() {
        let request = build_llama_cpp_request(
            "test-model",
            false,
            LiveCapabilities {
                max_tokens: 8192,
                supports_tools: true,
                supports_thinking: true,
                reasoning_efforts: None,
            },
            LanguageModelRequest {
                messages: vec![language_model::LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Thinking {
                            text: "reasoning".to_string(),
                            signature: None,
                        },
                        MessageContent::ToolUse(LanguageModelToolUse {
                            id: "call_1".into(),
                            name: "weather".into(),
                            raw_input: r#"{"city":"Oslo"}"#.to_string(),
                            input: language_model::LanguageModelToolUseInput::Json(
                                serde_json::json!({ "city": "Oslo" }),
                            ),
                            is_input_complete: true,
                            thought_signature: None,
                        }),
                    ],
                    cache: false,
                    reasoning_details: None,
                }],
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(request.messages.len(), 1);
        match &request.messages[0] {
            llama_cpp::ChatMessage::Assistant {
                content: None,
                reasoning_content: Some(reasoning_content),
                tool_calls,
            } => {
                assert_eq!(reasoning_content, "reasoning");
                assert_eq!(tool_calls.len(), 1);
            }
            message => panic!("unexpected message: {message:?}"),
        }
    }

    #[gpui::test]
    fn config_uses_live_capabilities_for_a_stable_model_id(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let provider = cx.update(|cx| {
            LlamaCppLanguageModelProvider::new(
                FakeHttpClient::with_404_response(),
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.run_until_parked();

        let cold = llama_cpp::Model {
            name: "m".to_string(),
            max_tokens: ASSUMED_UNLOADED_CONTEXT,
            supports_tools: true,
            ..Default::default()
        };
        provider
            .state
            .update(cx, |state, _| state.fetched_models = vec![cold]);
        write_recover(&provider.loading_progress)
            .insert("m".to_string(), SharedString::from("Loading 42%"));
        let selected = cx.update(|cx| provider.provided_models(cx)).remove(0);
        assert_eq!(selected.id.0.as_ref(), "m");
        assert_eq!(selected.name.0.as_ref(), "m · Loading 42%");
        assert!(!selected.supports_thinking);

        // The model finishes loading and re-discovery reports its real values.
        let loaded = llama_cpp::Model {
            name: "m".to_string(),
            max_tokens: 262_144,
            supports_thinking: true,
            ..Default::default()
        };
        provider.state.update(cx, |state, cx| {
            state.fetched_models = vec![loaded];
            sync_capability_cells(
                &state.capability_cells,
                &compute_effective_models(
                    &state.fetched_models,
                    LlamaCppLanguageModelProvider::settings(cx),
                ),
            );
        });
        write_recover(&provider.loading_progress).remove("m");

        let (config, capabilities) = cx
            .update(|cx| provider.config(&selected, cx))
            .expect("model is still offered");
        assert_eq!(config.name, "m");
        assert_eq!(
            capabilities,
            LiveCapabilities {
                max_tokens: 262_144,
                supports_tools: false,
                supports_thinking: true,
                reasoning_efforts: None,
            }
        );
        let refreshed = cx.update(|cx| provider.provided_models(cx)).remove(0);
        assert_eq!(refreshed.id, selected.id);
        assert_eq!(refreshed.name.0.as_ref(), "m");

        provider
            .state
            .update(cx, |state, _| state.fetched_models.clear());
        assert!(matches!(
            cx.update(|cx| provider.config(&selected, cx)),
            Err(LanguageModelCompletionError::ModelUnavailable { .. })
        ));
    }

    #[gpui::test]
    fn reasoning_effort_levels_follow_router_model_state(cx: &mut TestAppContext) {
        // Offers efforts but no thinking toggle, so it always thinks.
        const EFFORT_MODEL: &str = "test/effort-only:Q4";

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let effort_model_status = Arc::new(Mutex::new("unloaded"));
        let props_fail = Arc::new(Mutex::new(false));
        let props_queries = Arc::new(Mutex::new(Vec::new()));
        let http_client = FakeHttpClient::create({
            let effort_model_status = effort_model_status.clone();
            let props_fail = props_fail.clone();
            let props_queries = props_queries.clone();
            move |request| {
                let effort_model_status = *effort_model_status.lock();
                let props_fail = *props_fail.lock();
                let props_queries = props_queries.clone();
                async move {
                    let query = request.uri().query().unwrap_or_default().to_string();
                    let (status, body) = match request.uri().path() {
                        "/v1/models" => (
                            200,
                            serde_json::json!({ "data": [
                                { "id": EFFORT_MODEL, "status": { "value": effort_model_status } },
                                { "id": "toggle-only", "status": { "value": "loaded" } }
                            ] }),
                        ),
                        "/props" => {
                            props_queries.lock().push(query.clone());
                            if query == "model=toggle-only&autoload=false" {
                                (
                                    200,
                                    serde_json::json!({ "chat_template": "{{ enable_thinking }}" }),
                                )
                            } else if props_fail {
                                (500, serde_json::json!({}))
                            } else {
                                (
                                    200,
                                    serde_json::json!({ "chat_template_caps": {
                                        "reasoning_effort_levels":
                                            ["low", "high", "xhigh", "Ultra-Deep"]
                                    } }),
                                )
                            }
                        }
                        "/models/sse" => (404, serde_json::json!({})),
                        path => anyhow::bail!("unexpected request: {path}"),
                    };
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(http_client::AsyncBody::from(body.to_string()))?)
                }
            }
        });
        let provider = cx.update(|cx| {
            LlamaCppLanguageModelProvider::new(
                http_client,
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.run_until_parked();

        let model = |id: &str, cx: &mut TestAppContext| {
            cx.update(|cx| provider.provided_models(cx))
                .into_iter()
                .find(|model| model.id.0.as_ref() == id)
                .expect("model is offered")
        };
        let selected = model(EFFORT_MODEL, cx);
        // Resolves the request through the model captured before any load, as an
        // open conversation does.
        let requested_effort = |cx: &mut TestAppContext| {
            let (config, capabilities) = cx
                .update(|cx| provider.config(&selected, cx))
                .expect("model is still offered");
            build_llama_cpp_request(
                &config.name,
                config.supports_images,
                capabilities,
                LanguageModelRequest {
                    thinking_allowed: true,
                    thinking_effort: Some("xhigh".to_string()),
                    ..Default::default()
                },
            )
            .unwrap()
            .reasoning_effort
        };
        let refresh = |cx: &mut TestAppContext| {
            props_queries.lock().clear();
            cx.update(|cx| provider.refresh_models(cx));
            cx.run_until_parked();
        };

        assert_eq!(*props_queries.lock(), ["model=toggle-only&autoload=false"]);
        assert!(selected.supported_effort_levels.is_empty());
        assert!(selected.supports_disabling_thinking());
        assert_eq!(requested_effort(cx), None);

        *effort_model_status.lock() = "loaded";
        refresh(cx);
        assert!(
            props_queries
                .lock()
                .contains(&"model=test%2Feffort-only%3AQ4&autoload=false".to_string())
        );
        let loaded = model(EFFORT_MODEL, cx);
        assert!(loaded.supports_thinking);
        assert!(!loaded.supports_disabling_thinking());
        assert!(loaded.default_effort_level().is_none());
        assert_eq!(
            loaded
                .supported_effort_levels
                .iter()
                .map(|level| (level.name.as_ref(), level.value.as_ref()))
                .collect::<Vec<_>>(),
            [
                ("Low", "low"),
                ("High", "high"),
                ("Extra High", "xhigh"),
                ("Ultra-Deep", "Ultra-Deep"),
            ]
        );
        assert_eq!(requested_effort(cx).as_deref(), Some("xhigh"));
        let toggle_only = model("toggle-only", cx);
        assert!(toggle_only.supports_thinking);
        assert!(toggle_only.supported_effort_levels.is_empty());

        *effort_model_status.lock() = "sleeping";
        refresh(cx);
        assert_eq!(props_queries.lock().len(), 2);
        assert_eq!(model(EFFORT_MODEL, cx).supported_effort_levels.len(), 4);
        assert_eq!(requested_effort(cx).as_deref(), Some("xhigh"));

        *effort_model_status.lock() = "loaded";
        *props_fail.lock() = true;
        refresh(cx);
        assert!(model(EFFORT_MODEL, cx).supported_effort_levels.is_empty());
        assert_eq!(requested_effort(cx), None);

        *props_fail.lock() = false;
        refresh(cx);
        assert_eq!(requested_effort(cx).as_deref(), Some("xhigh"));

        *effort_model_status.lock() = "unloaded";
        refresh(cx);
        assert_eq!(*props_queries.lock(), ["model=toggle-only&autoload=false"]);
        let unloaded = model(EFFORT_MODEL, cx);
        assert!(unloaded.supported_effort_levels.is_empty());
        assert!(unloaded.supports_disabling_thinking());
        assert_eq!(requested_effort(cx), None);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .language_models
                    .get_or_insert_default()
                    .llama_cpp
                    .get_or_insert_default()
                    .available_models = Some(vec![AvailableModel {
                    name: EFFORT_MODEL.to_string(),
                    display_name: None,
                    max_tokens: 8192,
                    supports_tools: None,
                    supports_images: None,
                    supports_thinking: None,
                    reasoning_effort_levels: Some(vec!["medium".to_string(), "xhigh".to_string()]),
                }]);
            });
        });
        cx.run_until_parked();
        let configured = model(EFFORT_MODEL, cx);
        assert_eq!(configured.supported_effort_levels.len(), 2);
        assert!(configured.supports_disabling_thinking());
        assert_eq!(requested_effort(cx).as_deref(), Some("xhigh"));

        *effort_model_status.lock() = "loaded";
        refresh(cx);
        let loaded = model(EFFORT_MODEL, cx);
        assert_eq!(loaded.supported_effort_levels.len(), 4);
        assert!(!loaded.supports_disabling_thinking());
        assert_eq!(requested_effort(cx).as_deref(), Some("xhigh"));
    }

    #[gpui::test]
    fn registry_refreshes_models_while_credentials_are_pending(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
        let request_count = AtomicUsize::new(0);
        let http_client = FakeHttpClient::create(move |request| {
            let first_request = request_count.fetch_add(1, Ordering::SeqCst) == 0;
            async move {
                let (status, body) = match request.uri().path() {
                    "/v1/models" if first_request => (503, "not ready"),
                    "/v1/models" => (200, r#"{"data":[{"id":"refreshed-model"}]}"#),
                    "/props" => (200, "{}"),
                    path => anyhow::bail!("unexpected request: {path}"),
                };
                Ok(http_client::Response::builder()
                    .status(status)
                    .body(http_client::AsyncBody::from(body))?)
            }
        });
        let credentials = Arc::new(FakeCredentialsProvider::default());
        let pending_credentials = credentials.defer_read(LLAMA_CPP_API_URL);
        let provider = cx.update(|cx| {
            let provider = Arc::new(LlamaCppLanguageModelProvider::new(
                http_client,
                credentials.clone(),
                cx,
            ));
            provider.state.update(cx, |state, cx| {
                state.api_key_state = ApiKeyState::new(
                    LlamaCppLanguageModelProvider::api_url(cx),
                    EnvVar {
                        name: SharedString::from(API_KEY_ENV_VAR_NAME),
                        value: None,
                    },
                );
            });
            provider
        });
        cx.run_until_parked();
        let registry = cx.new(|_| LanguageModelRegistry::default());
        registry.update(cx, |registry, cx| {
            registry.register_provider(provider.clone(), cx);
            registry.authenticate_providers(cx);
        });
        cx.run_until_parked();
        assert!(cx.update(|cx| provider.provided_models(cx).is_empty()));
        credentials.assert_reads(&[LLAMA_CPP_API_URL]);

        registry.update(cx, |registry, cx| registry.authenticate_providers(cx));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| provider
                .provided_models(cx)
                .into_iter()
                .map(|model| model.id.0.to_string())
                .collect::<Vec<_>>()),
            ["refreshed-model"]
        );
        credentials.assert_reads(&[LLAMA_CPP_API_URL]);
        assert!(!pending_credentials.is_canceled());
        let provider_id = provider.id();
        drop(provider);
        registry.update(cx, |registry, cx| {
            registry.unregister_provider(provider_id, cx)
        });
        cx.run_until_parked();
        cx.update(|_| ());
        cx.run_until_parked();
        assert!(pending_credentials.is_canceled());
    }

    #[gpui::test]
    async fn does_not_fetch_models_when_ai_is_disabled(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
            cx.set_global(store);
        });

        let request_count = Arc::new(AtomicUsize::new(0));
        let (release_first_fetch, first_fetch_released) = futures::channel::oneshot::channel();
        let first_fetch_released = Arc::new(Mutex::new(Some(first_fetch_released)));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |request| {
                request_count.fetch_add(1, Ordering::SeqCst);
                let first_fetch_released = first_fetch_released.clone();
                async move {
                    let first_fetch_released = first_fetch_released.lock().take();
                    if let Some(first_fetch_released) = first_fetch_released {
                        first_fetch_released.await.ok();
                    }
                    let (status, body) = match request.uri().path() {
                        "/v1/models" => (200, r#"{"data":[{"id":"test-model"}]}"#),
                        "/props" => (200, "{}"),
                        path => anyhow::bail!("unexpected request: {path}"),
                    };
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(http_client::AsyncBody::from(body))?)
                }
            }
        });
        let provider = cx.update(|cx| {
            LlamaCppLanguageModelProvider::new(
                http_client,
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(false.into());
            });
        });
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert!(cx.update(|cx| provider.provided_models(cx)).is_empty());

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
        });
        cx.run_until_parked();
        release_first_fetch.send(()).ok();
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert!(cx.update(|cx| provider.provided_models(cx)).is_empty());

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(false.into());
            });
        });
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 3);
        assert_eq!(
            cx.update(|cx| provider
                .provided_models(cx)
                .into_iter()
                .map(|model| model.id.0.to_string())
                .collect::<Vec<_>>()),
            ["test-model"]
        );
    }

    #[gpui::test]
    async fn disables_model_event_stream_when_ai_is_disabled(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });

        let model_event_request_count = Arc::new(AtomicUsize::new(0));
        let (release_event_stream, event_stream_released) = futures::channel::oneshot::channel();
        let event_stream_released = Arc::new(Mutex::new(Some(event_stream_released)));
        let http_client = FakeHttpClient::create({
            let model_event_request_count = model_event_request_count.clone();
            move |request| {
                let model_event_request_count = model_event_request_count.clone();
                let event_stream_released = event_stream_released.clone();
                async move {
                    if request.uri().path() == "/models/sse" {
                        model_event_request_count.fetch_add(1, Ordering::SeqCst);
                        let event_stream_released = event_stream_released.lock().take();
                        if let Some(event_stream_released) = event_stream_released {
                            event_stream_released.await.ok();
                        }
                    }
                    let (status, body) = match request.uri().path() {
                        "/v1/models" => (
                            200,
                            r#"{"data":[{"id":"test-model","status":{"value":"loaded"}}]}"#,
                        ),
                        "/props" => (200, "{}"),
                        "/models/sse" => (200, ""),
                        path => anyhow::bail!("unexpected request: {path}"),
                    };
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(http_client::AsyncBody::from(body))?)
                }
            }
        });
        let provider = cx.update(|cx| {
            LlamaCppLanguageModelProvider::new(
                http_client,
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| provider
                .provided_models(cx)
                .into_iter()
                .map(|model| model.id.0.to_string())
                .collect::<Vec<_>>()),
            ["test-model"]
        );
        assert_eq!(model_event_request_count.load(Ordering::SeqCst), 1);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
        });
        cx.run_until_parked();
        release_event_stream.send(()).ok();
        cx.run_until_parked();
        assert_eq!(model_event_request_count.load(Ordering::SeqCst), 1);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(false.into());
            });
        });
        cx.run_until_parked();
        assert_eq!(model_event_request_count.load(Ordering::SeqCst), 2);
    }

    #[gpui::test]
    async fn authenticate_does_not_fetch_models_when_ai_is_disabled(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
            cx.set_global(store);
        });

        let request_count = Arc::new(AtomicUsize::new(0));
        let (release_fetch, fetch_released) = futures::channel::oneshot::channel();
        let fetch_released = Arc::new(Mutex::new(Some(fetch_released)));
        let http_client = FakeHttpClient::create({
            let request_count = request_count.clone();
            move |request| {
                request_count.fetch_add(1, Ordering::SeqCst);
                let fetch_released = fetch_released.clone();
                async move {
                    let fetch_released = fetch_released.lock().take();
                    if let Some(fetch_released) = fetch_released {
                        fetch_released.await.ok();
                    }
                    let (status, body) = match request.uri().path() {
                        "/v1/models" => (200, r#"{"data":[{"id":"test-model"}]}"#),
                        "/props" => (200, "{}"),
                        path => anyhow::bail!("unexpected request: {path}"),
                    };
                    Ok(http_client::Response::builder()
                        .status(status)
                        .body(http_client::AsyncBody::from(body))?)
                }
            }
        });
        let credentials_provider = Arc::new(FakeCredentialsProvider::default());
        credentials_provider
            .state
            .lock()
            .keys
            .insert(LLAMA_CPP_API_URL.to_string(), b"loaded-key".to_vec());
        let provider = cx
            .update(|cx| LlamaCppLanguageModelProvider::new(http_client, credentials_provider, cx));
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .language_models
                    .get_or_insert_default()
                    .llama_cpp
                    .get_or_insert_default()
                    .api_url = Some("http://localhost:9999".to_string());
            });
        });
        cx.run_until_parked();
        cx.update(|cx| provider.authenticate(cx)).await.ok();
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 0);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(false.into());
            });
        });
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);

        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.disable_ai = Some(true.into());
            });
        });
        cx.run_until_parked();
        release_fetch.send(()).ok();
        cx.run_until_parked();
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
        assert!(cx.update(|cx| provider.provided_models(cx)).is_empty());
    }

    #[gpui::test]
    async fn authenticate_fetches_models_after_loading_api_key(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let model_request_authorizations = Arc::new(Mutex::new(Vec::new()));
        let model_request_count = Arc::new(AtomicUsize::new(0));
        let http_client = FakeHttpClient::create({
            let model_request_authorizations = model_request_authorizations.clone();
            let model_request_count = model_request_count.clone();
            move |request| {
                let model_request_authorizations = model_request_authorizations.clone();
                let model_request_count = model_request_count.clone();
                async move {
                    let path = request.uri().path();
                    let authorization = request
                        .headers()
                        .get("Authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_string);

                    if path == "/v1/models" {
                        model_request_authorizations.lock().push(authorization);
                        let request_index = model_request_count.fetch_add(1, Ordering::SeqCst);
                        if request_index == 0 {
                            return Ok(http_client::Response::builder()
                                .status(503)
                                .body(http_client::AsyncBody::from("not ready"))?);
                        }

                        return Ok(http_client::Response::builder().status(200).body(
                            http_client::AsyncBody::from(
                                r#"{"data":[{"id":"test-model","meta":{"n_ctx":4096}}]}"#,
                            ),
                        )?);
                    }

                    if path == "/props" {
                        return Ok(http_client::Response::builder()
                            .status(200)
                            .body(http_client::AsyncBody::from("{}"))?);
                    }

                    Ok(http_client::Response::builder()
                        .status(404)
                        .body(http_client::AsyncBody::default())?)
                }
            }
        });
        let credentials_provider = Arc::new(FakeCredentialsProvider::default());
        credentials_provider
            .state
            .lock()
            .keys
            .insert(LLAMA_CPP_API_URL.to_string(), b"loaded-key".to_vec());
        let provider = cx
            .update(|cx| LlamaCppLanguageModelProvider::new(http_client, credentials_provider, cx));

        cx.run_until_parked();

        let result = cx.update(|cx| provider.authenticate(cx)).await;
        assert!(
            result.is_ok(),
            "authenticate should discover models after loading credentials"
        );
        assert_eq!(
            &*model_request_authorizations.lock(),
            &[None, Some("Bearer loaded-key".to_string())]
        );
    }

    #[gpui::test]
    async fn restart_fetch_models_task_records_error_on_failure(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let http_client = FakeHttpClient::create(|_request| async move {
            Ok(http_client::Response::builder()
                .status(500)
                .body(http_client::AsyncBody::from("server error"))?)
        });
        let credentials_provider = Arc::new(FakeCredentialsProvider::default());
        let provider = cx
            .update(|cx| LlamaCppLanguageModelProvider::new(http_client, credentials_provider, cx));
        cx.run_until_parked();

        cx.update(|cx| {
            provider
                .state
                .update(cx, |state, cx| state.restart_fetch_models_task(cx))
        });
        cx.run_until_parked();

        let error = cx.read(|cx| provider.state.read(cx).last_fetch_models_error.clone());
        assert!(
            error.is_some(),
            "a failed model fetch should be recorded, not silently dropped"
        );
    }
}
