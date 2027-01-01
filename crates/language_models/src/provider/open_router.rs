use anyhow::Result;

use credentials_provider::CredentialsProvider;
use futures::{FutureExt, StreamExt, future::BoxFuture};
use gpui::{App, AppContext, AsyncApp, Context, Entity, SharedString, Task};
use http_client::{CustomHeaders, HttpClient};
use language_model::chat_completion::ChatCompletionEventMapper;
use language_model::{
    ApiKeyConfiguration, ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionStream,
    LanguageModelEffortLevel, LanguageModelId, LanguageModelName, LanguageModelProvider,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelProviderState,
    LanguageModelRequest, LanguageModelToolChoice, LanguageModelToolChoiceSupport,
    LanguageModelToolResultContent, MessageContent, ModelRateLimiters, ProviderSettingsView, Role,
    env_var, unavailable_error,
};
use open_router::{
    Model, ModelMode as OpenRouterModelMode, OPEN_ROUTER_API_URL, ReasoningEffort,
    ResponseStreamEvent, list_models,
};
use settings::{OpenRouterAvailableModel as AvailableModel, Settings, SettingsStore};
use sha2::{Digest as _, Sha256};
use std::sync::{Arc, LazyLock};
use ui::IconName;
use util::ResultExt;

const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("openrouter");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("OpenRouter");

const API_KEY_ENV_VAR_NAME: &str = "OPENROUTER_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);
pub(crate) const RESERVED_HEADER_NAMES: &[&str] = &["HTTP-Referer", "X-Title"];

#[derive(Default, Clone, Debug, PartialEq)]
pub struct OpenRouterSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
}

pub struct OpenRouterLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    available_models: Vec<open_router::Model>,
    fetch_models_task: Option<Task<()>>,
    last_fetch_models_error: Option<String>,
}

impl State {
    fn is_authenticated(&self) -> bool {
        self.api_key_state.has_key()
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = OpenRouterLanguageModelProvider::api_url(cx);
        let task = self.api_key_state.store(
            api_url,
            api_key,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        );

        cx.spawn(async move |this, cx| {
            task.await?;
            this.update(cx, |this, cx| this.restart_fetch_models_task(cx))
                .ok();
            Ok(())
        })
    }

    fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = OpenRouterLanguageModelProvider::api_url(cx);
        let task = self.api_key_state.load_if_needed(
            api_url,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        );

        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| this.restart_fetch_models_task(cx))
                .ok();
            result
        })
    }

    fn fetch_models(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), LanguageModelCompletionError>> {
        let http_client = self.http_client.clone();
        let api_url = OpenRouterLanguageModelProvider::api_url(cx);
        let extra_headers = OpenRouterLanguageModelProvider::settings(cx)
            .custom_headers
            .clone();
        let Some(api_key) = self.api_key_state.key(&api_url) else {
            return Task::ready(Err(LanguageModelCompletionError::NoApiKey {
                provider: PROVIDER_NAME,
            }));
        };
        cx.spawn(async move |this, cx| {
            let models = list_models(http_client.as_ref(), &api_url, &api_key, &extra_headers)
                .await
                .map_err(LanguageModelCompletionError::from)?;

            this.update(cx, |this, cx| {
                this.available_models = models;
                cx.notify();
            })
            .map_err(|e| LanguageModelCompletionError::Other(e))?;

            Ok(())
        })
    }

    fn restart_fetch_models_task(&mut self, cx: &mut Context<Self>) {
        if self.is_authenticated() {
            let fetch_task = self.fetch_models(cx);
            let task = cx.spawn(async move |this, cx| {
                let result = fetch_task.await;
                this.update(cx, |this, _cx| {
                    this.last_fetch_models_error =
                        result.as_ref().err().map(|error| format!("{error:#}"));
                })
                .ok();
                result.log_err();
            });
            self.fetch_models_task.replace(task);
        } else {
            self.available_models.clear();
            self.last_fetch_models_error = None;
        }
    }
}

impl OpenRouterLanguageModelProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| {
            cx.observe_global::<SettingsStore>({
                let mut last_settings = OpenRouterLanguageModelProvider::settings(cx).clone();
                move |this: &mut State, cx| {
                    let current_settings = OpenRouterLanguageModelProvider::settings(cx);
                    let settings_changed = current_settings != &last_settings;
                    if settings_changed {
                        last_settings = current_settings.clone();
                        this.authenticate(cx).detach();
                        cx.notify();
                    }
                }
            })
            .detach();
            State {
                api_key_state: ApiKeyState::new(Self::api_url(cx), (*API_KEY_ENV_VAR).clone()),
                credentials_provider,
                http_client: http_client.clone(),
                available_models: Vec::new(),
                fetch_models_task: None,
                last_fetch_models_error: None,
            }
        });

        Self {
            http_client,
            state,
            request_limiters: ModelRateLimiters::default(),
        }
    }

    fn settings(cx: &App) -> &OpenRouterSettings {
        &crate::AllLanguageModelSettings::get_global(cx).open_router
    }

    fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            OPEN_ROUTER_API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }

    /// Every model this provider lists, in order: the fetched list, with
    /// settings entries replacing fetched ones of the same name or appended.
    fn open_router_models(&self, cx: &App) -> Vec<open_router::Model> {
        let mut models_from_api = self.state.read(cx).available_models.clone();
        let mut settings_models = Vec::new();

        for model in &Self::settings(cx).available_models {
            let mode = model.mode.unwrap_or_default();
            let (supported_efforts, default_effort) =
                if matches!(mode, OpenRouterModelMode::Adaptive) {
                    (
                        model.reasoning_effort.into_iter().collect(),
                        model.reasoning_effort,
                    )
                } else {
                    (Vec::new(), None)
                };
            settings_models.push(open_router::Model {
                name: model.name.clone(),
                display_name: model.display_name.clone(),
                max_tokens: model.max_tokens,
                max_output_tokens: model.max_output_tokens,
                supports_tools: model.supports_tools,
                supports_images: model.supports_images,
                mode,
                supported_efforts,
                default_effort,
                supports_max_tokens: false,
                mandatory_reasoning: false,
                provider: model.provider.clone(),
            });
        }

        for settings_model in &settings_models {
            if let Some(pos) = models_from_api
                .iter()
                .position(|m| m.name == settings_model.name)
            {
                models_from_api[pos] = settings_model.clone();
            } else {
                models_from_api.push(settings_model.clone());
            }
        }

        models_from_api
    }

    /// The listed model with `id`, or the built-in default model when `id`
    /// names it, even if the fetched list doesn't include it.
    fn open_router_model(&self, id: &str, cx: &App) -> Option<open_router::Model> {
        self.open_router_models(cx)
            .into_iter()
            .find(|listed| listed.id() == id)
            .or_else(|| {
                let default = open_router::Model::default();
                (default.id() == id).then_some(default)
            })
    }

    /// The current configuration of `model`, if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<open_router::Model, LanguageModelCompletionError> {
        self.open_router_model(model.id.0.as_ref(), cx)
            .ok_or_else(|| unavailable_error(model))
    }

    fn stream_open_router_request(
        &self,
        request: open_router::Request,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<
            futures::stream::BoxStream<
                'static,
                Result<ResponseStreamEvent, open_router::OpenRouterError>,
            >,
            LanguageModelCompletionError,
        >,
    > {
        let http_client = self.http_client.clone();
        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, cx| {
            let api_url = OpenRouterLanguageModelProvider::api_url(cx);
            let extra_headers = OpenRouterLanguageModelProvider::settings(cx)
                .custom_headers
                .clone();
            (state.api_key_state.key(&api_url), api_url, extra_headers)
        });

        async move {
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey {
                    provider: PROVIDER_NAME,
                });
            };
            let request = open_router::stream_completion(
                http_client.as_ref(),
                &api_url,
                &api_key,
                request,
                &extra_headers,
            );
            request.await.map_err(Into::into)
        }
        .boxed()
    }
}

impl LanguageModelProviderState for OpenRouterLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for OpenRouterLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiOpenRouter)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        let default = open_router::Model::default();
        self.open_router_model(default.id(), cx)
            .map(|model| language_model(&model))
    }

    fn default_fast_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.open_router_models(cx)
            .iter()
            .map(language_model)
            .collect()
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

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.read(cx);
        Some(ProviderSettingsView::ApiKey(ApiKeyConfiguration::new(
            state.api_key_state.has_key(),
            state.api_key_state.is_from_env_var(),
            state.api_key_state.env_var_name().clone(),
            "https://openrouter.ai/keys".into(),
        )))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }
}

impl LanguageModelClient for OpenRouterLanguageModelProvider {
    fn stream_completion(
        &self,
        model: &LanguageModel,
        request: LanguageModelRequest,
        cx: &AsyncApp,
    ) -> BoxFuture<'static, Result<LanguageModelCompletionStream, LanguageModelCompletionError>>
    {
        let config = match cx.update(|cx| self.config(model, cx)) {
            Ok(config) => config,
            Err(error) => return async move { Err(error) }.boxed(),
        };
        let request_limiter = self.request_limiters.for_model(&model.id);
        let openrouter_request =
            match into_open_router(request, &config, config.max_output_tokens()) {
                Ok(request) => request,
                Err(error) => return async move { Err(error.into()) }.boxed(),
            };
        log::debug!(
            "OpenRouter request: model={} max_tokens={:?} (from max_output_tokens)",
            openrouter_request.model,
            openrouter_request.max_tokens
        );
        let request = self.stream_open_router_request(openrouter_request, cx);
        let executor = cx.background_executor().clone();
        let future = request_limiter.stream(async move {
            let response = request.await?;
            let events = ChatCompletionEventMapper::new().map_stream(response);
            Ok(language_model::stream_in_background(
                events.boxed(),
                executor,
            ))
        });
        async move { Ok(future.await?.boxed()) }.boxed()
    }
}

fn language_model(model: &open_router::Model) -> LanguageModel {
    let efforts: &[ReasoningEffort] = if !model.supported_efforts.is_empty() {
        &model.supported_efforts
    } else if model.supports_max_tokens {
        &ReasoningEffort::OPENAI_COMPATIBLE_SELECTABLE
    } else {
        &[]
    };
    let default_effort = model
        .default_effort
        .or_else(|| model.supports_max_tokens.then_some(ReasoningEffort::Medium));
    let supported_effort_levels = efforts
        .iter()
        .map(|&effort| LanguageModelEffortLevel {
            name: effort.label().into(),
            value: effort.value().into(),
            is_default: Some(effort) == default_effort,
            supports_disabling_thinking: None,
        })
        .collect();
    LanguageModel {
        supports_tools: model.supports_tool_calls(),
        supports_streaming_tools: true,
        supports_thinking: matches!(
            model.mode,
            OpenRouterModelMode::Thinking { .. } | OpenRouterModelMode::Adaptive
        ),
        supports_disabling_thinking: !model.mandatory_reasoning,
        supported_effort_levels,
        max_output_tokens: model.max_output_tokens(),
        tool_choice_support: LanguageModelToolChoiceSupport::ALL,
        supports_images: model.supports_images.unwrap_or(false),
        ..LanguageModel::new(
            LanguageModelId::from(model.id().to_string()),
            LanguageModelName::from(model.display_name().to_string()),
            PROVIDER_ID,
            PROVIDER_NAME,
            format!("openrouter/{}", model.id()),
            model.max_token_count(),
        )
    }
}

pub fn into_open_router(
    request: LanguageModelRequest,
    model: &Model,
    max_output_tokens: Option<u64>,
) -> Result<open_router::Request> {
    let max_output_tokens = request.effective_max_output_tokens(max_output_tokens);
    if request.contains_custom_tool_input() {
        anyhow::bail!("OpenRouter does not support custom tools");
    }

    // Anthropic models via OpenRouter don't accept reasoning_details being echoed back
    // in requests - it's an output-only field for them. However, Gemini models require
    // the thought signatures to be echoed back for proper reasoning chain continuity.
    // Note: OpenRouter's model API provides an `architecture.tokenizer` field (e.g. "Claude",
    // "Gemini") which could replace this ID prefix check, but since this is the only place
    // we need this distinction, we're just using this less invasive check instead.
    // If we ever have a more formal distionction between the models in the future,
    // we should revise this to use that instead.
    // OpenRouter aliases are prefixed with `~` (e.g. `~anthropic/claude-sonnet-latest`).
    let is_anthropic_model = model.id().trim_start_matches('~').starts_with("anthropic/");
    let session_id = open_router_session_id(request.thread_id);

    let mut messages = Vec::new();
    let mut any_message_wants_cache = false;
    let mut last_cache_message_index: Option<usize> = None;

    for message in request.messages {
        let mut message_added_content = false;
        let reasoning_details_for_message = if is_anthropic_model {
            None
        } else {
            message.reasoning_details.clone()
        };

        let message_wants_cache = message.cache;
        if message_wants_cache {
            any_message_wants_cache = true;
        }

        for content in message.content {
            match content {
                MessageContent::Text(text) => {
                    add_message_content_part(
                        open_router::MessagePart::Text {
                            text,
                            cache_control: None,
                        },
                        message.role,
                        &mut messages,
                        reasoning_details_for_message.clone(),
                    );
                    message_added_content = true;
                }
                MessageContent::Thinking { .. } => {}
                MessageContent::RedactedThinking(_) => {}
                MessageContent::Compaction(_)
                | MessageContent::ToolSet(_)
                | MessageContent::ReasoningEffort { .. } => {}
                MessageContent::Image(image) => {
                    add_message_content_part(
                        open_router::MessagePart::Image {
                            image_url: image.to_base64_url(),
                        },
                        message.role,
                        &mut messages,
                        reasoning_details_for_message.clone(),
                    );
                    message_added_content = true;
                }
                MessageContent::ToolUse(tool_use) => {
                    let input = tool_use.input.as_json().ok_or_else(|| {
                        anyhow::anyhow!("OpenRouter does not support custom tool calls")
                    })?;
                    let tool_call = open_router::ToolCall {
                        id: tool_use.id.to_string(),
                        content: open_router::ToolCallContent::Function {
                            function: open_router::FunctionContent {
                                name: tool_use.name.to_string(),
                                arguments: serde_json::to_string(input).unwrap_or_default(),
                                thought_signature: tool_use.thought_signature.clone(),
                            },
                        },
                    };

                    if let Some(open_router::RequestMessage::Assistant { tool_calls, .. }) =
                        messages.last_mut()
                    {
                        tool_calls.push(tool_call);
                    } else {
                        messages.push(open_router::RequestMessage::Assistant {
                            content: None,
                            tool_calls: vec![tool_call],
                            reasoning_details: reasoning_details_for_message.clone(),
                        });
                    }
                    message_added_content = true;
                }
                MessageContent::ToolResult(tool_result) => {
                    let content: Vec<open_router::MessagePart> = tool_result
                        .content
                        .iter()
                        .map(|part| match part {
                            LanguageModelToolResultContent::Text(text) => {
                                open_router::MessagePart::Text {
                                    text: text.to_string(),
                                    cache_control: None,
                                }
                            }
                            LanguageModelToolResultContent::Image(image) => {
                                open_router::MessagePart::Image {
                                    image_url: image.to_base64_url(),
                                }
                            }
                        })
                        .collect();

                    messages.push(open_router::RequestMessage::Tool {
                        content: content.into(),
                        tool_call_id: tool_result.tool_use_id.to_string(),
                    });
                    message_added_content = true;
                }
            }
        }

        if message_wants_cache && message_added_content {
            last_cache_message_index = messages.len().checked_sub(1);
        }
    }

    if is_anthropic_model && any_message_wants_cache {
        // OpenRouter's top-level automatic cache_control restricts routing to
        // Anthropic direct; explicit block breakpoints also work on Bedrock and Vertex.
        if let Some(content) = last_cache_message_index
            .and_then(|index| messages.get_mut(index))
            .and_then(request_message_content_mut)
        {
            set_last_text_cache_control(content, cache_control(None));
        }

        if let Some(content) = messages.iter_mut().find_map(|message| match message {
            open_router::RequestMessage::System { content } => Some(content),
            _ => None,
        }) {
            set_last_text_cache_control(
                content,
                cache_control(Some(open_router::CacheTtl::OneHour)),
            );
        }
    }

    Ok(open_router::Request {
        model: model.id().into(),
        messages,
        stream: true,
        session_id,
        stop: request.stop,
        temperature: request.temperature.unwrap_or(0.4),
        max_tokens: max_output_tokens,
        parallel_tool_calls: (!request.tools.is_empty() && !model.supports_parallel_tool_calls())
            .then_some(false),
        usage: open_router::RequestUsage { include: true },
        reasoning: match model.mode {
            OpenRouterModelMode::Adaptive if request.thinking_allowed => {
                Some(open_router::Reasoning {
                    enabled: Some(true),
                    effort: request
                        .thinking_effort
                        .as_deref()
                        .and_then(|e| e.parse::<ReasoningEffort>().ok()),
                    max_tokens: None,
                    exclude: None,
                })
            }
            OpenRouterModelMode::Thinking { budget_tokens } if request.thinking_allowed => {
                Some(open_router::Reasoning {
                    enabled: Some(true),
                    effort: None,
                    max_tokens: budget_tokens,
                    exclude: None,
                })
            }
            OpenRouterModelMode::Adaptive | OpenRouterModelMode::Thinking { .. }
                if !model.mandatory_reasoning =>
            {
                Some(open_router::Reasoning {
                    enabled: Some(false),
                    effort: None,
                    max_tokens: None,
                    exclude: None,
                })
            }
            _ => None,
        },
        tools: request
            .tools
            .into_iter()
            .map(|tool| {
                let input_schema = match tool.input {
                    language_model::LanguageModelRequestToolInput::Function {
                        input_schema,
                        ..
                    } => input_schema,
                    language_model::LanguageModelRequestToolInput::Custom { .. } => {
                        return Err(anyhow::anyhow!("OpenRouter does not support custom tools"));
                    }
                };
                Ok(open_router::ToolDefinition::Function {
                    function: open_router::FunctionDefinition {
                        name: tool.name,
                        description: Some(tool.description),
                        parameters: Some(input_schema),
                    },
                })
            })
            .collect::<Result<_>>()?,
        tool_choice: request.tool_choice.map(|choice| match choice {
            LanguageModelToolChoice::Auto => open_router::ToolChoice::Auto,
            LanguageModelToolChoice::Any => open_router::ToolChoice::Required,
            LanguageModelToolChoice::None => open_router::ToolChoice::None,
        }),
        provider: model.provider.clone(),
    })
}

fn open_router_session_id(thread_id: Option<String>) -> Option<String> {
    thread_id.map(|thread_id| {
        let mut hasher = Sha256::new();
        hasher.update(b"zed-openrouter-session-v1\0");
        hasher.update(thread_id.as_bytes());
        format!("{:x}", hasher.finalize())
    })
}

fn cache_control(ttl: Option<open_router::CacheTtl>) -> open_router::CacheControl {
    open_router::CacheControl {
        cache_type: open_router::CacheControlType::Ephemeral,
        ttl,
    }
}

fn request_message_content_mut(
    message: &mut open_router::RequestMessage,
) -> Option<&mut open_router::MessageContent> {
    match message {
        open_router::RequestMessage::User { content }
        | open_router::RequestMessage::System { content }
        | open_router::RequestMessage::Tool { content, .. } => Some(content),
        open_router::RequestMessage::Assistant {
            content: Some(content),
            ..
        } => Some(content),
        open_router::RequestMessage::Assistant { content: None, .. } => None,
    }
}

fn set_last_text_cache_control(
    content: &mut open_router::MessageContent,
    cache_control: open_router::CacheControl,
) {
    match content {
        open_router::MessageContent::Plain(text) => {
            let text = std::mem::take(text);
            *content =
                open_router::MessageContent::Multipart(vec![open_router::MessagePart::Text {
                    text,
                    cache_control: Some(cache_control),
                }]);
        }
        open_router::MessageContent::Multipart(parts) => {
            for part in parts.iter_mut().rev() {
                if let open_router::MessagePart::Text {
                    cache_control: target,
                    ..
                } = part
                {
                    *target = Some(cache_control);
                    break;
                }
            }
        }
    }
}

fn add_message_content_part(
    new_part: open_router::MessagePart,
    role: Role,
    messages: &mut Vec<open_router::RequestMessage>,
    reasoning_details: Option<Arc<serde_json::Value>>,
) {
    match (role, messages.last_mut()) {
        (Role::User, Some(open_router::RequestMessage::User { content }))
        | (Role::System, Some(open_router::RequestMessage::System { content })) => {
            content.push_part(new_part);
        }
        (
            Role::Assistant,
            Some(open_router::RequestMessage::Assistant {
                content: Some(content),
                ..
            }),
        ) => {
            content.push_part(new_part);
        }
        _ => {
            messages.push(match role {
                Role::User => open_router::RequestMessage::User {
                    content: open_router::MessageContent::from(vec![new_part]),
                },
                Role::Assistant => open_router::RequestMessage::Assistant {
                    content: Some(open_router::MessageContent::from(vec![new_part])),
                    tool_calls: Vec::new(),
                    reasoning_details,
                },
                Role::System => open_router::RequestMessage::System {
                    content: open_router::MessageContent::from(vec![new_part]),
                },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn test_session_id_is_stable_without_exposing_thread_id() {
        let model = open_router::Model::new(
            "openai/gpt-4o",
            Some("GPT-4o"),
            Some(128000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );
        let thread_id = "internal-thread-id";
        let request = |max_output_tokens| LanguageModelRequest {
            thread_id: Some(thread_id.to_string()),
            max_output_tokens,
            messages: vec![language_model::LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        for (requested, maximum, expected) in [
            (None, None, None),
            (None, Some(4096), Some(4096)),
            (Some(1024), Some(4096), Some(1024)),
            (Some(8192), Some(4096), Some(4096)),
        ] {
            let result = into_open_router(request(requested), &model, maximum).unwrap();
            assert_eq!(
                result.session_id,
                open_router_session_id(Some(thread_id.into()))
            );
            assert_ne!(result.session_id.as_deref(), Some(thread_id));
            assert_ne!(
                result.session_id,
                open_router_session_id(Some("another-thread-id".into()))
            );
            assert_eq!(
                serde_json::to_value(result).unwrap()["max_tokens"].as_u64(),
                expected
            );
        }
    }

    #[gpui::test]
    async fn test_model_max_output_tokens_is_sent_as_max_tokens() {
        let mut model = open_router::Model::new(
            "anthropic/claude-haiku-5.5",
            Some("Claude Haiku 5.5"),
            Some(128000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );
        model.max_output_tokens = Some(4096);

        let request = |max_output_tokens| LanguageModelRequest {
            max_output_tokens,
            messages: vec![language_model::LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        for (requested, expected) in [
            (None, Some(4096)),
            (Some(1024), Some(1024)),
            (Some(8192), Some(4096)),
        ] {
            let result =
                into_open_router(request(requested), &model, model.max_output_tokens()).unwrap();
            assert_eq!(
                serde_json::to_value(result).unwrap()["max_tokens"].as_u64(),
                expected
            );
        }
    }

    #[gpui::test]
    async fn test_anthropic_model_caching_two_tier() {
        let model = open_router::Model::new(
            "anthropic/claude-sonnet-4-5",
            Some("Claude Sonnet"),
            Some(200000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );

        let request = LanguageModelRequest {
            messages: vec![
                language_model::LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Text("Hi there!".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("What is 2+2?".to_string())],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let result = into_open_router(request, &model, None).unwrap();

        let system_cache = result.messages.iter().find_map(|m| {
            if let open_router::RequestMessage::System { content } = m {
                if let open_router::MessageContent::Multipart(parts) = content {
                    parts.iter().last().and_then(|p| {
                        if let open_router::MessagePart::Text { cache_control, .. } = p {
                            *cache_control
                        } else {
                            None
                        }
                    })
                } else {
                    None
                }
            } else {
                None
            }
        });
        assert!(
            matches!(
                system_cache,
                Some(open_router::CacheControl {
                    cache_type: open_router::CacheControlType::Ephemeral,
                    ttl: Some(open_router::CacheTtl::OneHour),
                })
            ),
            "System message should have 1h cache_control, got: {system_cache:?}"
        );

        let tail_cache = result.messages.last().and_then(|last_message| {
            if let open_router::RequestMessage::User { content } = last_message {
                if let open_router::MessageContent::Multipart(parts) = content {
                    parts.iter().last().and_then(|part| {
                        if let open_router::MessagePart::Text { cache_control, .. } = part {
                            *cache_control
                        } else {
                            None
                        }
                    })
                } else {
                    None
                }
            } else {
                None
            }
        });
        assert!(
            matches!(
                tail_cache,
                Some(open_router::CacheControl {
                    cache_type: open_router::CacheControlType::Ephemeral,
                    ttl: None,
                })
            ),
            "Last cache:true message should have 5min cache_control, got: {tail_cache:?}"
        );

        for (i, message) in result.messages.iter().enumerate() {
            let is_system = matches!(message, open_router::RequestMessage::System { .. });
            let is_last = i == result.messages.len() - 1;
            if is_system || is_last {
                continue;
            }
            let parts: Option<&Vec<open_router::MessagePart>> = match message {
                open_router::RequestMessage::User { content }
                | open_router::RequestMessage::System { content }
                | open_router::RequestMessage::Tool { content, .. } => {
                    if let open_router::MessageContent::Multipart(parts) = content {
                        Some(parts)
                    } else {
                        None
                    }
                }
                open_router::RequestMessage::Assistant {
                    content: Some(content),
                    ..
                } => {
                    if let open_router::MessageContent::Multipart(parts) = content {
                        Some(parts)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(parts) = parts {
                for part in parts {
                    if let open_router::MessagePart::Text { cache_control, .. } = part {
                        assert!(
                            cache_control.is_none(),
                            "Message {i} should not have cache_control"
                        );
                    }
                }
            }
        }
    }

    #[gpui::test]
    async fn test_anthropic_model_no_cache_when_no_cache_flag() {
        let model = open_router::Model::new(
            "anthropic/claude-sonnet-4-5",
            Some("Claude Sonnet"),
            Some(200000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );

        let request = LanguageModelRequest {
            messages: vec![
                language_model::LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let result = into_open_router(request, &model, None).unwrap();

        for message in &result.messages {
            let content = match message {
                open_router::RequestMessage::User { content }
                | open_router::RequestMessage::System { content } => Some(content),
                _ => None,
            };
            if let Some(content) = content {
                if let open_router::MessageContent::Multipart(parts) = content {
                    for part in parts {
                        if let open_router::MessagePart::Text { cache_control, .. } = part {
                            assert!(
                                cache_control.is_none(),
                                "No message should have cache_control when no cache:true flags"
                            );
                        }
                    }
                }
            }
        }
    }

    #[gpui::test]
    async fn test_non_anthropic_model_no_cache_control() {
        let model = open_router::Model::new(
            "openai/gpt-4o",
            Some("GPT-4o"),
            Some(128000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );

        let request = LanguageModelRequest {
            messages: vec![
                language_model::LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".to_string())],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let result = into_open_router(request, &model, None).unwrap();

        for message in &result.messages {
            let content = match message {
                open_router::RequestMessage::User { content }
                | open_router::RequestMessage::System { content } => Some(content),
                _ => None,
            };
            if let Some(content) = content {
                if let open_router::MessageContent::Multipart(parts) = content {
                    for part in parts {
                        if let open_router::MessagePart::Text { cache_control, .. } = part {
                            assert!(
                                cache_control.is_none(),
                                "Non-Anthropic model should never have cache_control"
                            );
                        }
                    }
                }
            }
        }
    }

    #[gpui::test]
    async fn test_anthropic_alias_model_uses_anthropic_request_handling() {
        let model = open_router::Model::new(
            "~anthropic/claude-sonnet-latest",
            None,
            Some(200000),
            Some(true),
            Some(false),
            None,
            None,
            None,
            false,
            None,
        );

        let request = LanguageModelRequest {
            messages: vec![
                language_model::LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Text("Hi there!".to_string())],
                    cache: false,
                    reasoning_details: Some(Arc::new(serde_json::json!([{
                        "type": "reasoning.text"
                    }]))),
                },
                language_model::LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("What is 2+2?".to_string())],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            ..Default::default()
        };

        let result = into_open_router(request, &model, None).unwrap();

        let has_cache_control = result.messages.iter().any(|message| match message {
            open_router::RequestMessage::System {
                content: open_router::MessageContent::Multipart(parts),
            }
            | open_router::RequestMessage::User {
                content: open_router::MessageContent::Multipart(parts),
            } => parts.iter().any(|part| {
                matches!(
                    part,
                    open_router::MessagePart::Text {
                        cache_control: Some(_),
                        ..
                    }
                )
            }),
            _ => false,
        });
        assert!(has_cache_control, "Alias should get cache_control");

        let echoes_reasoning_details = result.messages.iter().any(|message| {
            matches!(
                message,
                open_router::RequestMessage::Assistant {
                    reasoning_details: Some(_),
                    ..
                }
            )
        });
        assert!(
            !echoes_reasoning_details,
            "Alias should not echo reasoning_details back"
        );
    }

    #[gpui::test]
    async fn test_into_open_router_sends_requested_effort() {
        let model = open_router::Model::new(
            "z-ai/glm-5.2",
            Some("GLM 5.2"),
            Some(1_048_576),
            Some(true),
            Some(false),
            Some(OpenRouterModelMode::Adaptive),
            Some(vec![
                open_router::ReasoningEffort::XHigh,
                open_router::ReasoningEffort::High,
            ]),
            Some(open_router::ReasoningEffort::High),
            false,
            None,
        );
        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            thinking_allowed: true,
            thinking_effort: Some("xhigh".to_string()),
            ..Default::default()
        };

        let result = into_open_router(request, &model, None).unwrap();
        let reasoning = result.reasoning.expect("reasoning should be set");
        assert_eq!(reasoning.effort, Some(open_router::ReasoningEffort::XHigh));
        assert_eq!(
            reasoning.max_tokens, None,
            "max_tokens should not be sent when effort is used"
        );
        assert_eq!(reasoning.exclude, None);
        assert_eq!(reasoning.enabled, Some(true));
    }

    #[gpui::test]
    async fn test_into_open_router_disables_reasoning_when_thinking_not_allowed() {
        let model = open_router::Model::new(
            "z-ai/glm-5.2",
            Some("GLM 5.2"),
            Some(1_048_576),
            Some(true),
            Some(false),
            Some(OpenRouterModelMode::Adaptive),
            Some(vec![
                open_router::ReasoningEffort::XHigh,
                open_router::ReasoningEffort::High,
            ]),
            Some(open_router::ReasoningEffort::High),
            false,
            None,
        );
        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            thinking_allowed: false,
            thinking_effort: Some("high".to_string()),
            ..Default::default()
        };

        let result = into_open_router(request, &model, None).unwrap();
        let reasoning = result.reasoning.expect("reasoning should be set");
        assert_eq!(reasoning.enabled, Some(false));
        assert_eq!(
            reasoning.effort, None,
            "effort should not be sent when reasoning is disabled"
        );
        assert_eq!(reasoning.max_tokens, None);
    }

    struct TestCredentialsProvider;

    impl CredentialsProvider for TestCredentialsProvider {
        fn read_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Option<(String, Vec<u8>)>>> + 'a>,
        > {
            Box::pin(async { Ok(None) })
        }

        fn write_credentials<'a>(
            &'a self,
            _url: &'a str,
            _username: &'a str,
            _password: &'a [u8],
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }

        fn delete_credentials<'a>(
            &'a self,
            _url: &'a str,
            _cx: &'a AsyncApp,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[gpui::test]
    async fn settings_max_output_tokens_flows_into_model_and_request(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.set_user_settings(
                    &serde_json::json!({
                        "language_models": {
                            "open_router": {
                                "available_models": [{
                                    "name": "anthropic/claude-haiku-5.5",
                                    "max_tokens": 128000,
                                    "max_output_tokens": 4096
                                }]
                            }
                        }
                    })
                    .to_string(),
                    cx,
                )
            })
            .result()
            .expect("test settings should parse");
        });

        let http_client = http_client::FakeHttpClient::create(|_request| async move {
            Ok(http_client::Response::builder()
                .status(404)
                .body(http_client::AsyncBody::from(""))?)
        });
        let provider = cx.update(|cx| {
            OpenRouterLanguageModelProvider::new(http_client, Arc::new(TestCredentialsProvider), cx)
        });

        let model = cx
            .read(|cx| {
                provider
                    .open_router_models(cx)
                    .into_iter()
                    .find(|model| model.id() == "anthropic/claude-haiku-5.5")
            })
            .expect("settings model should be listed");
        assert_eq!(model.max_output_tokens(), Some(4096));

        let language_model = language_model(&model);
        assert_eq!(language_model.max_output_tokens, Some(4096));

        let request = LanguageModelRequest {
            messages: vec![language_model::LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };
        let result = into_open_router(request, &model, model.max_output_tokens()).unwrap();
        assert_eq!(
            serde_json::to_value(result).unwrap()["max_tokens"].as_u64(),
            Some(4096)
        );
    }

    #[gpui::test]
    async fn restart_fetch_models_task_records_error_on_failure(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let http_client =
            http_client::FakeHttpClient::create(|_request| async move {
                Ok(http_client::Response::builder().status(401).body(
                    http_client::AsyncBody::from(r#"{"error":{"message":"invalid key"}}"#),
                )?)
            });
        let provider = cx.update(|cx| {
            OpenRouterLanguageModelProvider::new(http_client, Arc::new(TestCredentialsProvider), cx)
        });

        cx.update(|cx| provider.set_api_key(Some("test-key".to_string()), cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let error = cx.read(|cx| provider.state.read(cx).last_fetch_models_error.clone());
        assert!(
            error.is_some(),
            "a failed model fetch should be recorded, not silently dropped"
        );
    }
}
