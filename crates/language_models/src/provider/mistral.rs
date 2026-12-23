use anyhow::{Result, anyhow};
use collections::{BTreeMap, HashMap};
use credentials_provider::CredentialsProvider;

use futures::{FutureExt, Stream, StreamExt, future::BoxFuture};
use gpui::{App, AppContext, AsyncApp, Context, Entity, Global, SharedString, Task};
use http_client::{CustomHeaders, HttpClient};
use language_model::{
    ApiKeyConfiguration, ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCompletionStream, LanguageModelEffortLevel, LanguageModelId, LanguageModelName,
    LanguageModelProvider, LanguageModelProviderId, LanguageModelProviderName,
    LanguageModelProviderState, LanguageModelRequest, LanguageModelToolChoice,
    LanguageModelToolChoiceSupport, LanguageModelToolResultContent, LanguageModelToolUse,
    MessageContent, ModelRateLimiters, PromptCompactionStrategy, ProviderSettingsView, RateLimiter,
    Role, StopReason, TokenUsage, env_var, unavailable_error,
};
pub use mistral::{MISTRAL_API_URL, StreamResponse};
pub use settings::MistralAvailableModel as AvailableModel;
use settings::{Settings, SettingsStore};
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use strum::IntoEnumIterator;
use ui::IconName;

use language_model::util::{fix_streamed_json, parse_tool_arguments};

const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("mistral");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("Mistral");

const API_KEY_ENV_VAR_NAME: &str = "MISTRAL_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);
pub(crate) const RESERVED_HEADER_NAMES: &[&str] = &["x-affinity"];

#[derive(Default, Clone, Debug, PartialEq)]
pub struct MistralSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
}

pub struct MistralLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    pub state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
}

impl State {
    fn is_authenticated(&self) -> bool {
        self.api_key_state.has_key()
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = MistralLanguageModelProvider::api_url(cx);
        self.api_key_state.store(
            api_url,
            api_key,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        )
    }

    fn authenticate(&mut self, cx: &mut Context<Self>) -> Task<Result<(), AuthenticateError>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = MistralLanguageModelProvider::api_url(cx);
        self.api_key_state.load_if_needed(
            api_url,
            |this| &mut this.api_key_state,
            credentials_provider,
            cx,
        )
    }
}

struct GlobalMistralLanguageModelProvider(Arc<MistralLanguageModelProvider>);

impl Global for GlobalMistralLanguageModelProvider {}

impl MistralLanguageModelProvider {
    pub fn global(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Arc<Self> {
        if let Some(this) = cx.try_global::<GlobalMistralLanguageModelProvider>() {
            return this.0.clone();
        }
        let state = cx.new(|cx| {
            cx.observe_global::<SettingsStore>(|this: &mut State, cx| {
                let credentials_provider = this.credentials_provider.clone();
                let api_url = Self::api_url(cx);
                this.api_key_state.handle_url_change(
                    api_url,
                    |this| &mut this.api_key_state,
                    credentials_provider,
                    cx,
                );
                cx.notify();
            })
            .detach();
            State {
                api_key_state: ApiKeyState::new(Self::api_url(cx), (*API_KEY_ENV_VAR).clone()),
                credentials_provider,
            }
        });

        let this = Arc::new(Self {
            http_client,
            state,
            request_limiters: ModelRateLimiters::default(),
        });
        cx.set_global(GlobalMistralLanguageModelProvider(this));
        cx.global::<GlobalMistralLanguageModelProvider>().0.clone()
    }

    /// Every model this provider offers, keyed by id: the built-in models,
    /// with settings entries added or overriding built-in ones.
    fn mistral_models(&self, cx: &App) -> BTreeMap<String, mistral::Model> {
        let mut models = BTreeMap::default();

        for model in mistral::Model::iter() {
            if !matches!(model, mistral::Model::Custom { .. }) {
                models.insert(model.id().to_string(), model);
            }
        }

        for model in &Self::settings(cx).available_models {
            models.insert(
                model.name.clone(),
                mistral::Model::Custom {
                    name: model.name.clone(),
                    display_name: model.display_name.clone(),
                    max_tokens: model.max_tokens,
                    max_output_tokens: model.max_output_tokens,
                    max_completion_tokens: model.max_completion_tokens,
                    supports_tools: model.supports_tools,
                    supports_images: model.supports_images,
                    supports_thinking: model.supports_thinking,
                },
            );
        }

        models
    }

    /// The current configuration of `model`, if this provider still offers it.
    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<mistral::Model, LanguageModelCompletionError> {
        if http_client::Url::parse(&Self::api_url(cx))
            .is_ok_and(|url| mistral::is_retired_codestral(&url, &model.id.0))
        {
            return Err(unavailable_error(model));
        }
        self.mistral_models(cx)
            .remove(model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))
    }

    fn stream_mistral_request(
        &self,
        request_limiter: &RateLimiter,
        request: mistral::Request,
        affinity: Option<String>,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<futures::stream::BoxStream<'static, Result<mistral::StreamResponse>>>,
    > {
        let http_client = self.http_client.clone();

        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, cx| {
            let api_url = MistralLanguageModelProvider::api_url(cx);
            let extra_headers = MistralLanguageModelProvider::settings(cx)
                .custom_headers
                .clone();
            (state.api_key_state.key(&api_url), api_url, extra_headers)
        });

        let future = request_limiter.stream(async move {
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey {
                    provider: PROVIDER_NAME,
                });
            };
            let request = mistral::stream_completion(
                http_client.as_ref(),
                &api_url,
                &api_key,
                request,
                affinity,
                &extra_headers,
            );
            let response = request.await?;
            Ok(response)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }

    fn settings(cx: &App) -> &MistralSettings {
        &crate::AllLanguageModelSettings::get_global(cx).mistral
    }

    pub fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            mistral::MISTRAL_API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }
}

impl LanguageModelProviderState for MistralLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for MistralLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiMistral)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.mistral_models(cx)
            .get(mistral::Model::default().id())
            .map(language_model)
    }

    fn default_fast_model(&self, cx: &App) -> Option<LanguageModel> {
        self.mistral_models(cx)
            .get(mistral::Model::default_fast().id())
            .map(language_model)
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        let url = http_client::Url::parse(&Self::api_url(cx)).ok();
        self.mistral_models(cx)
            .values()
            .map(|config| {
                let mut model = language_model(config);
                if url
                    .as_ref()
                    .is_some_and(|url| mistral::is_retired_codestral(url, config.id()))
                {
                    // Keep saved selections resolvable so they can't fall back to another provider.
                    model.disabled_reason = Some(language_model::DisabledReason::new(
                        "Mistral retired hosted Codestral. Choose another model.",
                    ));
                }
                model
            })
            .collect()
    }

    fn is_authenticated(&self, cx: &App) -> bool {
        self.state.read(cx).is_authenticated()
    }

    fn authenticate(&self, cx: &mut App) -> Task<Result<(), AuthenticateError>> {
        self.state.update(cx, |state, cx| state.authenticate(cx))
    }

    fn settings_view(&self, cx: &mut App) -> Option<ProviderSettingsView> {
        let state = self.state.read(cx);
        Some(ProviderSettingsView::ApiKey(ApiKeyConfiguration::new(
            state.api_key_state.has_key(),
            state.api_key_state.is_from_env_var(),
            state.api_key_state.env_var_name().clone(),
            "https://console.mistral.ai/api-keys".into(),
        )))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }
}

impl LanguageModelClient for MistralLanguageModelProvider {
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
        let (request, affinity) =
            match into_mistral(request, config.clone(), config.max_output_tokens()) {
                Ok(request) => request,
                Err(error) => return async move { Err(error.into()) }.boxed(),
            };
        let stream = self.stream_mistral_request(&request_limiter, request, affinity, cx);
        let executor = cx.background_executor().clone();

        async move {
            let stream = stream.await?;
            let mapper = MistralEventMapper::new();
            Ok(language_model::stream_in_background(
                mapper.map_stream(stream).boxed(),
                executor,
            ))
        }
        .boxed()
    }
}

fn language_model(model: &mistral::Model) -> LanguageModel {
    let supports_tools = model.supports_tools();
    let supported_effort_levels = model
        .reasoning_efforts()
        .iter()
        .map(|effort| LanguageModelEffortLevel {
            name: effort.display_name().into(),
            value: effort.as_str().into(),
            is_default: *effort == mistral::ReasoningEffort::High,
            supports_disabling_thinking: None,
        })
        .collect::<Vec<_>>();

    LanguageModel {
        supports_tools,
        supports_streaming_tools: true,
        tool_choice_support: LanguageModelToolChoiceSupport {
            auto: supports_tools,
            any: supports_tools,
            none: supports_tools,
        },
        prompt_compaction_strategy: PromptCompactionStrategy::PreserveRequestPrefix,
        supports_images: model.supports_images(),
        supports_thinking: model.supports_thinking(),
        supports_disabling_thinking: model.supports_disabling_thinking(),
        supported_effort_levels: supported_effort_levels.into(),
        max_output_tokens: model.max_output_tokens(),
        ..LanguageModel::new(
            LanguageModelId::from(model.id().to_string()),
            LanguageModelName::from(model.display_name().to_string()),
            PROVIDER_ID,
            PROVIDER_NAME,
            format!("mistral/{}", model.id()),
            model.max_token_count(),
        )
    }
}

fn into_mistral_reasoning_effort(
    model: &mistral::Model,
    request: &LanguageModelRequest,
) -> Option<mistral::ReasoningEffort> {
    if !model.supports_thinking() {
        return None;
    }

    if !request.thinking_allowed {
        return model
            .supports_disabling_thinking()
            .then_some(mistral::ReasoningEffort::None);
    }

    let requested_effort = request
        .thinking_effort
        .as_deref()
        .and_then(|effort| match effort {
            "low" => Some(mistral::ReasoningEffort::Low),
            "medium" => Some(mistral::ReasoningEffort::Medium),
            "high" => Some(mistral::ReasoningEffort::High),
            "xhigh" => Some(mistral::ReasoningEffort::XHigh),
            "max" => Some(mistral::ReasoningEffort::Max),
            _ => None,
        });

    Some(
        requested_effort
            .filter(|effort| model.reasoning_efforts().contains(effort))
            .unwrap_or(mistral::ReasoningEffort::High),
    )
}

pub fn into_mistral(
    request: LanguageModelRequest,
    model: mistral::Model,
    max_output_tokens: Option<u64>,
) -> Result<(mistral::Request, Option<String>)> {
    let max_output_tokens = match (request.max_output_tokens, max_output_tokens) {
        (Some(requested), Some(cap)) => Some(requested.min(cap)),
        (Some(requested), None) => Some(requested),
        // Custom models keep their configured cap even when the caller leaves the limit unset.
        (None, Some(cap)) if matches!(model, mistral::Model::Custom { .. }) => Some(cap),
        (None, _) => None,
    };
    if request.contains_custom_tool_input() {
        anyhow::bail!("Mistral does not support custom tools");
    }

    let stream = true;

    let mut messages = Vec::new();
    for message in &request.messages {
        match message.role {
            Role::User => {
                let mut message_content = mistral::MessageContent::empty();
                for content in &message.content {
                    match content {
                        MessageContent::Text(text) => {
                            message_content
                                .push_part(mistral::MessagePart::Text { text: text.clone() });
                        }
                        MessageContent::Image(image_content) => {
                            if model.supports_images() {
                                message_content.push_part(mistral::MessagePart::ImageUrl {
                                    image_url: image_content.to_base64_url(),
                                });
                            }
                        }
                        MessageContent::Thinking { text, .. } => {
                            if model.supports_thinking() {
                                message_content.push_part(mistral::MessagePart::Thinking {
                                    thinking: vec![mistral::ThinkingPart::Text {
                                        text: text.clone(),
                                    }],
                                });
                            }
                        }
                        MessageContent::RedactedThinking(_) => {}
                        MessageContent::Compaction(_) | MessageContent::ReasoningEffort { .. } => {}
                        MessageContent::ToolUse(_) => {
                            // Tool use is not supported in User messages for Mistral
                        }
                        MessageContent::ToolResult(tool_result) => {
                            let mut text_parts: Vec<String> = Vec::new();
                            for part in &tool_result.content {
                                match part {
                                    LanguageModelToolResultContent::Text(text) => {
                                        text_parts.push(text.to_string());
                                    }
                                    LanguageModelToolResultContent::Image(_) => {
                                        text_parts.push("[Tool responded with an image, but Zed doesn't support these in Mistral models yet]".to_string());
                                    }
                                }
                            }
                            messages.push(mistral::RequestMessage::Tool {
                                content: text_parts.join("\n"),
                                tool_call_id: tool_result.tool_use_id.to_string(),
                            });
                        }
                    }
                }
                if !matches!(message_content, mistral::MessageContent::Plain { ref content } if content.is_empty())
                {
                    messages.push(mistral::RequestMessage::User {
                        content: message_content,
                    });
                }
            }
            Role::Assistant => {
                for content in &message.content {
                    match content {
                        MessageContent::Text(text) if text.is_empty() => {
                            // Mistral API returns a 400 if there's neither content nor tool_calls
                        }
                        MessageContent::Text(text) => {
                            messages.push(mistral::RequestMessage::Assistant {
                                content: Some(mistral::MessageContent::Plain {
                                    content: text.clone(),
                                }),
                                tool_calls: Vec::new(),
                            });
                        }
                        MessageContent::Thinking { text, .. } => {
                            if model.supports_thinking() {
                                messages.push(mistral::RequestMessage::Assistant {
                                    content: Some(mistral::MessageContent::Multipart {
                                        content: vec![mistral::MessagePart::Thinking {
                                            thinking: vec![mistral::ThinkingPart::Text {
                                                text: text.clone(),
                                            }],
                                        }],
                                    }),
                                    tool_calls: Vec::new(),
                                });
                            }
                        }
                        MessageContent::RedactedThinking(_) => {}
                        MessageContent::Image(_) => {}
                        MessageContent::Compaction(_) | MessageContent::ReasoningEffort { .. } => {}
                        MessageContent::ToolUse(tool_use) => {
                            let input = tool_use.input.as_json().ok_or_else(|| {
                                anyhow!("Mistral does not support custom tool calls")
                            })?;
                            let tool_call = mistral::ToolCall {
                                id: tool_use.id.to_string(),
                                content: mistral::ToolCallContent::Function {
                                    function: mistral::FunctionContent {
                                        name: tool_use.name.to_string(),
                                        arguments: serde_json::to_string(input).unwrap_or_default(),
                                    },
                                },
                            };

                            if let Some(mistral::RequestMessage::Assistant { tool_calls, .. }) =
                                messages.last_mut()
                            {
                                tool_calls.push(tool_call);
                            } else {
                                messages.push(mistral::RequestMessage::Assistant {
                                    content: None,
                                    tool_calls: vec![tool_call],
                                });
                            }
                        }
                        MessageContent::ToolResult(_) => {
                            // Tool results are not supported in Assistant messages
                        }
                    }
                }
            }
            Role::System => {
                for content in &message.content {
                    match content {
                        MessageContent::Text(text) => {
                            messages.push(mistral::RequestMessage::System {
                                content: mistral::MessageContent::Plain {
                                    content: text.clone(),
                                },
                            });
                        }
                        MessageContent::Thinking { text, .. } => {
                            if model.supports_thinking() {
                                messages.push(mistral::RequestMessage::System {
                                    content: mistral::MessageContent::Multipart {
                                        content: vec![mistral::MessagePart::Thinking {
                                            thinking: vec![mistral::ThinkingPart::Text {
                                                text: text.clone(),
                                            }],
                                        }],
                                    },
                                });
                            }
                        }
                        MessageContent::RedactedThinking(_) => {}
                        MessageContent::Compaction(_) | MessageContent::ReasoningEffort { .. } => {}
                        MessageContent::Image(_)
                        | MessageContent::ToolUse(_)
                        | MessageContent::ToolResult(_) => {
                            // Images and tools are not supported in System messages
                        }
                    }
                }
            }
        }
    }

    let reasoning_effort = into_mistral_reasoning_effort(&model, &request);

    Ok((
        mistral::Request {
            model: model.id().to_string(),
            messages,
            stream,
            stream_options: if stream {
                Some(mistral::StreamOptions {
                    stream_tool_calls: Some(true),
                })
            } else {
                None
            },
            max_tokens: max_output_tokens,
            temperature: request.temperature,
            response_format: None,
            tool_choice: match request.tool_choice {
                Some(LanguageModelToolChoice::Auto) if !request.tools.is_empty() => {
                    Some(mistral::ToolChoice::Auto)
                }
                Some(LanguageModelToolChoice::Any) if !request.tools.is_empty() => {
                    Some(mistral::ToolChoice::Any)
                }
                Some(LanguageModelToolChoice::None) => Some(mistral::ToolChoice::None),
                _ if !request.tools.is_empty() => Some(mistral::ToolChoice::Auto),
                _ => None,
            },
            parallel_tool_calls: if !request.tools.is_empty() {
                Some(false)
            } else {
                None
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
                            return Err(anyhow::anyhow!("Mistral does not support custom tools"));
                        }
                    };
                    Ok(mistral::ToolDefinition::Function {
                        function: mistral::FunctionDefinition {
                            name: tool.name,
                            description: Some(tool.description),
                            parameters: Some(input_schema),
                        },
                    })
                })
                .collect::<Result<_>>()?,
            reasoning_effort,
        },
        request.thread_id,
    ))
}

pub struct MistralEventMapper {
    tool_calls_by_index: HashMap<usize, RawToolCall>,
}

impl MistralEventMapper {
    pub fn new() -> Self {
        Self {
            tool_calls_by_index: HashMap::default(),
        }
    }

    pub fn map_stream(
        mut self,
        events: Pin<Box<dyn Send + Stream<Item = Result<StreamResponse>>>>,
    ) -> impl Stream<Item = Result<LanguageModelCompletionEvent, LanguageModelCompletionError>>
    {
        events.flat_map(move |event| {
            futures::stream::iter(match event {
                Ok(event) => self.map_event(event),
                Err(error) => vec![Err(LanguageModelCompletionError::from(error))],
            })
        })
    }

    pub fn map_event(
        &mut self,
        event: mistral::StreamResponse,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let Some(choice) = event.choices.first() else {
            return vec![Err(LanguageModelCompletionError::from(anyhow!(
                "Response contained no choices"
            )))];
        };

        let mut events = Vec::new();
        if let Some(content) = choice.delta.content.as_ref() {
            match content {
                mistral::MessageContentDelta::Text(text) => {
                    events.push(Ok(LanguageModelCompletionEvent::Text(text.clone())));
                }
                mistral::MessageContentDelta::Parts(parts) => {
                    for part in parts {
                        match part {
                            mistral::MessagePart::Text { text } => {
                                events.push(Ok(LanguageModelCompletionEvent::Text(text.clone())));
                            }
                            mistral::MessagePart::Thinking { thinking } => {
                                for tp in thinking.iter().cloned() {
                                    match tp {
                                        mistral::ThinkingPart::Text { text } => {
                                            events.push(Ok(
                                                LanguageModelCompletionEvent::Thinking {
                                                    text,
                                                    signature: None,
                                                },
                                            ));
                                        }
                                    }
                                }
                            }
                            mistral::MessagePart::ImageUrl { .. } => {
                                // We currently don't emit a separate event for images in responses.
                            }
                        }
                    }
                }
            }
        }

        if let Some(tool_calls) = choice.delta.tool_calls.as_ref() {
            for tool_call in tool_calls {
                let entry = self.tool_calls_by_index.entry(tool_call.index).or_default();

                if let Some(tool_id) = tool_call.id.clone()
                    && !tool_id.is_empty()
                    && tool_id != "null"
                {
                    entry.id = tool_id;
                }

                if let Some(function) = tool_call.function.as_ref() {
                    if let Some(name) = function.name.clone()
                        && !name.is_empty()
                    {
                        entry.name = name;
                    }

                    if let Some(arguments) = function.arguments.clone() {
                        entry.arguments.push_str(&arguments);
                    }
                }

                if !entry.id.is_empty() && !entry.name.is_empty() {
                    if let Ok(input) = serde_json::from_str::<serde_json::Value>(
                        &fix_streamed_json(&entry.arguments),
                    ) {
                        events.push(Ok(LanguageModelCompletionEvent::ToolUse(
                            LanguageModelToolUse {
                                id: entry.id.clone().into(),
                                name: entry.name.as_str().into(),
                                is_input_complete: false,
                                input: language_model::LanguageModelToolUseInput::Json(input),
                                raw_input: entry.arguments.clone(),
                                thought_signature: None,
                            },
                        )));
                    }
                }
            }
        }

        if let Some(usage) = event.usage {
            events.push(Ok(LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: usage.prompt_tokens,
                output_tokens: usage.completion_tokens,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 0,
            })));
        }

        if let Some(finish_reason) = choice.finish_reason.as_deref() {
            match finish_reason {
                "stop" => {
                    events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn)));
                }
                "tool_calls" => {
                    events.extend(self.process_tool_calls());
                    events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::ToolUse)));
                }
                unexpected => {
                    log::error!("Unexpected Mistral stop_reason: {unexpected:?}");
                    events.push(Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn)));
                }
            }
        }

        events
    }

    fn process_tool_calls(
        &mut self,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let mut results = Vec::new();

        for (_, tool_call) in self.tool_calls_by_index.drain() {
            if tool_call.id.is_empty() || tool_call.name.is_empty() {
                results.push(Err(LanguageModelCompletionError::from(anyhow!(
                    "Received incomplete tool call: missing id or name"
                ))));
                continue;
            }

            match parse_tool_arguments(&tool_call.arguments) {
                Ok(input) => results.push(Ok(LanguageModelCompletionEvent::ToolUse(
                    LanguageModelToolUse {
                        id: tool_call.id.into(),
                        name: tool_call.name.into(),
                        is_input_complete: true,
                        input: language_model::LanguageModelToolUseInput::Json(input),
                        raw_input: tool_call.arguments,
                        thought_signature: None,
                    },
                ))),
                Err(error) => {
                    results.push(Ok(LanguageModelCompletionEvent::ToolUseJsonParseError {
                        id: tool_call.id.into(),
                        tool_name: tool_call.name.into(),
                        raw_input: tool_call.arguments.into(),
                        json_parse_error: error.to_string(),
                    }))
                }
            }
        }

        results
    }
}

#[derive(Default)]
struct RawToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use credentials_provider::test_support::FakeCredentialsProvider;
    use futures::AsyncReadExt as _;
    use gpui::TestAppContext;
    use http_client::{AsyncBody, FakeHttpClient, Method, Response};
    use language_model::{
        LanguageModelImage, LanguageModelRegistry, LanguageModelRequestMessage, MessageContent,
        SelectedModel,
    };
    use parking_lot::Mutex;
    use serde_json::{Value, json};
    fn tool_call_chunk(
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
        finish_reason: Option<&str>,
    ) -> mistral::StreamResponse {
        mistral::StreamResponse {
            id: "resp".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "test".into(),
            choices: vec![mistral::StreamChoice {
                index: 0,
                delta: mistral::StreamDelta {
                    role: None,
                    content: None,
                    tool_calls: if finish_reason.is_some() {
                        None
                    } else {
                        Some(vec![mistral::ToolCallChunk {
                            index: 0,
                            id: id.map(Into::into),
                            function: Some(mistral::FunctionChunk {
                                name: name.map(Into::into),
                                arguments: arguments.map(Into::into),
                            }),
                        }])
                    },
                },
                finish_reason: finish_reason.map(Into::into),
            }],
            usage: None,
        }
    }

    #[test]
    fn test_streaming_tool_call_ignores_null_id() {
        // Mistral's streaming API sometimes sends `"id": "null"` in continuation chunks.
        let mut mapper = MistralEventMapper::new();

        mapper.map_event(tool_call_chunk(
            Some("real_id_123"),
            Some("read_file"),
            Some("{\"path\":"),
            None,
        ));
        mapper.map_event(tool_call_chunk(
            Some("null"),
            None,
            Some("\"a.txt\"}"),
            None,
        ));
        let events = mapper.map_event(tool_call_chunk(None, None, None, Some("tool_calls")));

        let Ok(LanguageModelCompletionEvent::ToolUse(tool_use)) = &events[0] else {
            panic!("Expected first event to be ToolUse, got: {:?}", events[0]);
        };

        assert_eq!(tool_use.id.to_string(), "real_id_123");
        assert_eq!(tool_use.name.as_ref(), "read_file");
        assert_eq!(
            tool_use.input,
            language_model::LanguageModelToolUseInput::Json(serde_json::json!({"path": "a.txt"}))
        );
    }

    #[gpui::test]
    fn hosted_codestral_remains_resolvable_but_unavailable(cx: &mut App) {
        use gpui::BorrowAppContext as _;

        let store = SettingsStore::test(cx);
        cx.set_global(store);
        let provider = MistralLanguageModelProvider::global(
            http_client::FakeHttpClient::with_404_response(),
            Arc::new(credentials_provider::test_support::FakeCredentialsProvider::default()),
            cx,
        );
        assert_eq!(
            provider
                .default_model(cx)
                .expect("default model")
                .id
                .0
                .as_ref(),
            "mistral-large-latest"
        );
        for (api_url, hosted) in [
            (MISTRAL_API_URL, true),
            ("https://custom.example/v1", false),
        ] {
            let settings = serde_json::json!({"language_models": {"mistral": {
                "api_url": api_url,
                "available_models": [
                    {"name":"codestral-2508", "max_tokens": 128000},
                    {"name":"my-deployment", "max_tokens": 128000}
                ]
            }}});
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store
                    .set_user_settings(&settings.to_string(), cx)
                    .expect("Mistral settings");
            });
            let models = provider.provided_models(cx);
            for (id, retired) in [
                ("codestral-latest", hosted),
                ("codestral-2508", hosted),
                ("my-deployment", false),
            ] {
                let model = models
                    .iter()
                    .find(|model| model.id.0.as_ref() == id)
                    .expect("configured model");
                assert_eq!(model.disabled_reason.is_some(), retired);
                assert_eq!(
                    matches!(
                        provider.config(model, cx),
                        Err(LanguageModelCompletionError::ModelUnavailable { .. })
                    ),
                    retired
                );
            }
        }
    }

    #[test]
    fn test_into_mistral_basic_conversion() {
        let request = |max_output_tokens| LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("System prompt".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".into())],
                    cache: false,
                    reasoning_details: None,
                },
                // should skip empty assistant messages
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Text("".into())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            temperature: Some(0.5),
            tools: vec![],
            tool_choice: None,
            thread_id: Some("abcdef".into()),
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            thinking_allowed: true,
            thinking_effort: None,
            speed: Default::default(),
            compact_at_tokens: None,
            max_output_tokens,
        };

        for (requested, maximum, expected) in [
            (None, None, None),
            (None, Some(4096), None),
            (Some(1024), Some(4096), Some(1024)),
            (Some(8192), Some(4096), Some(4096)),
            (Some(1024), None, Some(1024)),
        ] {
            let (mistral_request, affinity) = into_mistral(
                request(requested),
                mistral::Model::MistralSmallLatest,
                maximum,
            )
            .unwrap();
            assert_eq!(mistral_request.model, "mistral-small-latest");
            assert_eq!(mistral_request.temperature, Some(0.5));
            assert_eq!(mistral_request.messages.len(), 2);
            assert!(mistral_request.stream);
            assert_eq!(affinity, Some("abcdef".into()));
            assert_eq!(
                serde_json::to_value(mistral_request).unwrap()["max_tokens"].as_u64(),
                expected
            );
        }
    }

    #[test]
    fn test_max_tokens_omitted_unless_requested() {
        let ceiling = mistral::Model::Mistral5Flash.max_output_tokens().unwrap();
        assert_eq!(ceiling, 262_144);

        let request = |max_output_tokens| LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            max_output_tokens,
            ..Default::default()
        };

        let (mistral_request, _) =
            into_mistral(request(None), mistral::Model::Mistral5Flash, Some(ceiling)).unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert!(body.get("max_tokens").is_none());

        let (mistral_request, _) = into_mistral(
            request(Some(1024)),
            mistral::Model::Mistral5Flash,
            Some(ceiling),
        )
        .unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert_eq!(body["max_tokens"].as_u64(), Some(1024));

        let (mistral_request, _) = into_mistral(
            request(Some(ceiling * 2)),
            mistral::Model::Mistral5Flash,
            Some(ceiling),
        )
        .unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert_eq!(body["max_tokens"].as_u64(), Some(ceiling));
    }

    #[test]
    fn test_custom_model_cap_preserved_when_unset() {
        let custom = mistral::Model::Custom {
            name: "my-model".into(),
            display_name: None,
            max_tokens: 4096,
            max_output_tokens: Some(1024),
            max_completion_tokens: None,
            supports_tools: None,
            supports_images: None,
            supports_thinking: None,
        };

        let request = |max_output_tokens| LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            max_output_tokens,
            ..Default::default()
        };

        let (mistral_request, _) = into_mistral(request(None), custom.clone(), Some(1024)).unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert_eq!(body["max_tokens"].as_u64(), Some(1024));

        let (mistral_request, _) =
            into_mistral(request(Some(512)), custom.clone(), Some(1024)).unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert_eq!(body["max_tokens"].as_u64(), Some(512));

        let (mistral_request, _) = into_mistral(request(Some(2048)), custom, Some(1024)).unwrap();
        let body = serde_json::to_value(&mistral_request).unwrap();
        assert_eq!(body["max_tokens"].as_u64(), Some(1024));
    }

    #[test]
    fn test_builtin_model_catalog() {
        let models = mistral::Model::iter()
            .filter(|model| !matches!(model, mistral::Model::Custom { .. }))
            .collect::<Vec<_>>();
        let model_ids = models.iter().map(|model| model.id()).collect::<Vec<_>>();

        assert_eq!(
            model_ids,
            vec![
                "codestral-latest",
                "mistral-5-flash",
                "mistral-5-nano",
                "mistral-large-latest",
                "mistral-medium-latest",
                "mistral-small-latest",
                "ministral-3b-latest",
                "ministral-8b-latest",
                "ministral-14b-latest",
                "zai-glm-latest",
                "zai-glm-5-3-flash",
                "deepseek-v4-1-flash-1017",
            ]
        );
        assert_eq!(mistral::Model::default().id(), "mistral-large-latest");
        assert_eq!(mistral::Model::default_fast().id(), "mistral-small-latest");
    }

    #[test]
    fn test_language_model_reasoning_efforts() {
        let large = language_model(&mistral::Model::MistralLargeLatest);
        assert_eq!(large.max_token_count, 1_048_576);
        assert!(large.supports_thinking);
        assert!(!large.supports_disabling_thinking);
        assert_eq!(
            large
                .supported_effort_levels()
                .iter()
                .map(|level| level.value.as_ref())
                .collect::<Vec<_>>(),
            vec!["low", "medium", "high"]
        );
        assert_eq!(
            large
                .default_effort_level()
                .map(|level| level.value.to_string()),
            Some("high".into())
        );

        let deepseek = language_model(&mistral::Model::DeepseekV41Flash1017);
        assert!(deepseek.supports_images);
        assert!(deepseek.supports_disabling_thinking);
        assert_eq!(
            deepseek
                .supported_effort_levels()
                .iter()
                .map(|level| level.value.as_ref())
                .collect::<Vec<_>>(),
            vec!["low", "high", "xhigh", "max"]
        );
    }

    #[test]
    fn test_into_mistral_reasoning_effort() {
        let request = |thinking_allowed, thinking_effort: Option<&str>| LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            thinking_allowed,
            thinking_effort: thinking_effort.map(Into::into),
            speed: Default::default(),
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let custom_thinking = mistral::Model::Custom {
            name: "custom-thinking".into(),
            display_name: None,
            max_tokens: 1024,
            max_output_tokens: None,
            max_completion_tokens: None,
            supports_tools: Some(true),
            supports_images: None,
            supports_thinking: Some(true),
        };
        let cases = vec![
            (
                mistral::Model::MistralSmallLatest,
                true,
                None,
                Some(mistral::ReasoningEffort::High),
            ),
            (
                mistral::Model::MistralSmallLatest,
                false,
                None,
                Some(mistral::ReasoningEffort::None),
            ),
            (
                mistral::Model::MistralLargeLatest,
                true,
                Some("medium"),
                Some(mistral::ReasoningEffort::Medium),
            ),
            (
                mistral::Model::Mistral5Flash,
                true,
                Some("low"),
                Some(mistral::ReasoningEffort::Low),
            ),
            (
                mistral::Model::ZaiGlmLatest,
                true,
                Some("max"),
                Some(mistral::ReasoningEffort::Max),
            ),
            (
                mistral::Model::ZaiGlmLatest,
                true,
                Some("medium"),
                Some(mistral::ReasoningEffort::High),
            ),
            (mistral::Model::ZaiGlmLatest, false, None, None),
            (
                mistral::Model::DeepseekV41Flash1017,
                true,
                Some("xhigh"),
                Some(mistral::ReasoningEffort::XHigh),
            ),
            (
                mistral::Model::DeepseekV41Flash1017,
                false,
                None,
                Some(mistral::ReasoningEffort::None),
            ),
            (
                custom_thinking,
                true,
                Some("max"),
                Some(mistral::ReasoningEffort::High),
            ),
        ];

        for (model, thinking_allowed, thinking_effort, expected) in cases {
            let (mistral_request, _) =
                into_mistral(request(thinking_allowed, thinking_effort), model, None)
                    .expect("should be able to convert request");

            assert_eq!(mistral_request.reasoning_effort, expected);
        }
    }

    #[test]
    fn test_reasoning_effort_serialization() {
        for (effort, expected) in [
            (mistral::ReasoningEffort::None, "none"),
            (mistral::ReasoningEffort::Low, "low"),
            (mistral::ReasoningEffort::Medium, "medium"),
            (mistral::ReasoningEffort::High, "high"),
            (mistral::ReasoningEffort::XHigh, "xhigh"),
            (mistral::ReasoningEffort::Max, "max"),
        ] {
            assert_eq!(serde_json::to_value(effort).unwrap(), expected);
        }
    }

    #[test]
    fn test_into_mistral_with_image() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![
                    MessageContent::Text("What's in this image?".into()),
                    MessageContent::Image(LanguageModelImage {
                        source: "base64data".into(),
                    }),
                ],
                cache: false,
                reasoning_details: None,
            }],
            tools: vec![],
            tool_choice: None,
            temperature: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let (mistral_request, _) =
            into_mistral(request, mistral::Model::MistralSmallLatest, None).unwrap();

        assert_eq!(mistral_request.messages.len(), 1);
        assert!(matches!(
            &mistral_request.messages[0],
            mistral::RequestMessage::User {
                content: mistral::MessageContent::Multipart { .. }
            }
        ));

        if let mistral::RequestMessage::User {
            content: mistral::MessageContent::Multipart { content },
        } = &mistral_request.messages[0]
        {
            assert_eq!(content.len(), 2);
            assert!(matches!(
                &content[0],
                mistral::MessagePart::Text { text } if text == "What's in this image?"
            ));
            assert!(matches!(
                &content[1],
                mistral::MessagePart::ImageUrl { image_url } if image_url.starts_with("data:image/png;base64,")
            ));
        }
    }

    #[gpui::test]
    async fn provider_catalog_and_defaults_reach_registry(cx: &mut TestAppContext) {
        let provider = cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            language_model::init(cx);
            MistralLanguageModelProvider::global(
                FakeHttpClient::with_404_response(),
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.update(|cx| provider.set_api_key(Some("verification".into()), cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let registry = cx.read(|cx| LanguageModelRegistry::global(cx));
        cx.update(|cx| {
            registry.update(cx, |registry, cx| {
                registry.register_provider(provider.clone(), cx);
                registry.set_should_use_fallback(true);
                assert!(registry.default_model().is_none());
                registry.authenticate_providers(cx);
            })
        });
        cx.run_until_parked();

        let (default_model, fast_model, models) = cx.read(|cx| {
            let registry = registry.read(cx);
            (
                registry.default_model(),
                registry.default_fast_model(cx),
                registry.available_models(cx).collect::<Vec<_>>(),
            )
        });

        assert_eq!(
            default_model.as_ref().map(|model| model.id.0.as_ref()),
            Some("mistral-large-latest")
        );
        assert_eq!(
            fast_model.as_ref().map(|model| model.id.0.as_ref()),
            Some("mistral-small-latest")
        );
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.0.as_ref())
                .collect::<Vec<_>>(),
            vec![
                "codestral-latest",
                "deepseek-v4-1-flash-1017",
                "ministral-14b-latest",
                "ministral-3b-latest",
                "ministral-8b-latest",
                "mistral-5-flash",
                "mistral-5-nano",
                "mistral-large-latest",
                "mistral-medium-latest",
                "mistral-small-latest",
                "zai-glm-5-3-flash",
                "zai-glm-latest",
            ]
        );

        let default_model = default_model.unwrap();
        assert_eq!(default_model.max_token_count, 1_048_576);
        assert!(default_model.supports_tools);
        assert!(default_model.supports_images);
        assert!(default_model.supports_thinking);
        assert!(!default_model.supports_disabling_thinking);
        assert_eq!(
            default_model
                .supported_effort_levels()
                .iter()
                .map(|level| level.value.as_ref())
                .collect::<Vec<_>>(),
            vec!["low", "medium", "high"]
        );
        assert_eq!(
            default_model
                .default_effort_level()
                .map(|level| level.value.to_string()),
            Some("high".into())
        );

        let fast_model = fast_model.unwrap();
        assert_eq!(fast_model.max_token_count, 262_144);
        assert!(fast_model.supports_images);
        assert!(fast_model.supports_thinking);

        let selected = cx.update(|cx| {
            registry.update(cx, |registry, cx| {
                registry.select_model(
                    &SelectedModel {
                        provider: LanguageModelProviderId::new("mistral"),
                        model: LanguageModelId::from("deepseek-v4-1-flash-1017".to_string()),
                    },
                    cx,
                )
            })
        });
        let selected = selected.unwrap();
        assert!(selected.supports_disabling_thinking);
        assert_eq!(
            selected
                .supported_effort_levels()
                .iter()
                .map(|level| level.value.as_ref())
                .collect::<Vec<_>>(),
            vec!["low", "high", "xhigh", "max"]
        );
    }

    #[gpui::test]
    async fn completion_request_and_stream_work_end_to_end(cx: &mut TestAppContext) {
        let captured_requests = Arc::new(Mutex::new(Vec::new()));
        let http_client = FakeHttpClient::create({
            let captured_requests = captured_requests.clone();
            move |mut request| {
                let captured_requests = captured_requests.clone();
                async move {
                    assert_eq!(request.method(), Method::POST);
                    let method = request.method().to_string();
                    let uri = request.uri().to_string();
                    let has_authorization = request.headers().contains_key("authorization");
                    let mut body = String::new();
                    request.body_mut().read_to_string(&mut body).await?;
                    let body: Value = serde_json::from_str(&body)?;
                    captured_requests
                        .lock()
                        .push((method, uri, has_authorization, body));

                    let chunk = |content: Value, finish_reason: Value, usage: Value| {
                        json!({
                            "id": "resp",
                            "object": "chat.completion.chunk",
                            "created": 0,
                            "model": "mistral-large-latest",
                            "choices": [{
                                "index": 0,
                                "delta": {
                                    "role": "assistant",
                                    "content": content,
                                },
                                "finish_reason": finish_reason,
                            }],
                            "usage": usage,
                        })
                        .to_string()
                    };
                    let response = format!(
                        "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                        chunk(
                            json!([{
                                "type": "thinking",
                                "thinking": [{"type": "text", "text": "reasoning"}],
                            }]),
                            Value::Null,
                            Value::Null,
                        ),
                        chunk(json!("answer"), Value::Null, Value::Null),
                        chunk(
                            Value::Null,
                            json!("stop"),
                            json!({
                                "prompt_tokens": 3,
                                "completion_tokens": 5,
                                "total_tokens": 8,
                            }),
                        ),
                    );
                    Ok(Response::builder()
                        .status(200)
                        .body(AsyncBody::from(response))?)
                }
            }
        });
        let provider = cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            MistralLanguageModelProvider::global(
                http_client,
                Arc::new(FakeCredentialsProvider::default()),
                cx,
            )
        });
        cx.update(|cx| provider.set_api_key(Some("verification".into()), cx))
            .await
            .unwrap();
        cx.run_until_parked();

        let model = cx.read(|cx| provider.default_model(cx)).unwrap();
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Reply with OK".into())],
                cache: false,
                reasoning_details: None,
            }],
            thinking_allowed: true,
            thinking_effort: Some("low".into()),
            ..Default::default()
        };
        let events = provider
            .stream_completion(&model, request, &cx.to_async())
            .await
            .unwrap()
            .collect::<Vec<_>>()
            .await;

        assert_eq!(events.len(), 4, "{events:#?}");
        assert!(
            matches!(
                &events[0],
                Ok(LanguageModelCompletionEvent::Thinking { text, .. }) if text == "reasoning"
            ),
            "{events:#?}"
        );
        assert!(matches!(
            &events[1],
            Ok(LanguageModelCompletionEvent::Text(text)) if text == "answer"
        ));
        assert!(matches!(
            &events[2],
            Ok(LanguageModelCompletionEvent::UsageUpdate(usage))
                if usage.input_tokens == 3 && usage.output_tokens == 5
        ));
        assert!(matches!(
            &events[3],
            Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn))
        ));

        let captured_requests = captured_requests.lock();
        assert_eq!(captured_requests.len(), 1);
        let (method, uri, has_authorization, body) = &captured_requests[0];
        assert_eq!(method, "POST");
        assert_eq!(uri, "https://api.mistral.ai/v1/chat/completions");
        assert!(has_authorization);
        assert_eq!(body["model"], json!("mistral-large-latest"));
        assert_eq!(body["reasoning_effort"], json!("low"));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["stream_options"]["stream_tool_calls"], json!(true));
        assert_eq!(body["messages"][0]["role"], json!("user"));
        assert_eq!(body["messages"][0]["content"], json!("Reply with OK"));
    }
}
