use anyhow::Result;
use collections::{BTreeMap, HashMap};
use credentials_provider::CredentialsProvider;
use futures::{AsyncReadExt, FutureExt, StreamExt, future::BoxFuture};
use gpui::{App, AppContext, AsyncApp, Context, Entity, SharedString, Task};
use http_client::{
    AsyncBody, CustomHeaders, HttpClient, Method, Request as HttpRequest, RequestBuilderExt, http,
};
use language_model::chat_completion::{ChatCompletionEventMapper, ResponseStreamEvent};
use language_model::{
    ApiKeyConfiguration, ApiKeyState, AuthenticateError, EnvVar, IconOrSvg, LanguageModel,
    LanguageModelClient, LanguageModelCompletionError, LanguageModelCompletionStream,
    LanguageModelId, LanguageModelName, LanguageModelProvider, LanguageModelProviderId,
    LanguageModelProviderName, LanguageModelProviderState, LanguageModelRequest,
    LanguageModelToolChoiceSupport, ModelRateLimiters, ProviderSettingsView, RateLimiter, env_var,
    unavailable_error,
};
use serde::Deserialize;
pub use settings::FluenceAvailableModel as AvailableModel;
pub use settings::OpenAiCompatibleModelCapabilities as ModelCapabilities;
use settings::{Settings, SettingsStore};
use std::sync::{Arc, LazyLock};
use ui::IconName;
use util::ResultExt;

const PROVIDER_ID: LanguageModelProviderId = LanguageModelProviderId::new("fluence");
const PROVIDER_NAME: LanguageModelProviderName = LanguageModelProviderName::new("Fluence");

const API_URL: &str = "https://api.fluence.cloud/v1";
const API_KEYS_URL: &str = "https://inference.fluence.cloud/app/keys";
const API_KEY_ENV_VAR_NAME: &str = "FLUENCE_API_KEY";
static API_KEY_ENV_VAR: LazyLock<EnvVar> = env_var!(API_KEY_ENV_VAR_NAME);

const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;

#[derive(Default, Clone, Debug, PartialEq)]
pub struct FluenceSettings {
    pub api_url: String,
    pub available_models: Vec<AvailableModel>,
    pub custom_headers: CustomHeaders,
}

pub struct FluenceLanguageModelProvider {
    http_client: Arc<dyn HttpClient>,
    state: Entity<State>,
    request_limiters: ModelRateLimiters,
}

pub struct State {
    api_key_state: ApiKeyState,
    credentials_provider: Arc<dyn CredentialsProvider>,
    http_client: Arc<dyn HttpClient>,
    available_models: Vec<AvailableModel>,
    fetch_models_task: Option<Task<()>>,
    last_fetch_models_error: Option<String>,
}

impl State {
    fn is_authenticated(&self) -> bool {
        self.api_key_state.has_key()
    }

    fn set_api_key(&mut self, api_key: Option<String>, cx: &mut Context<Self>) -> Task<Result<()>> {
        let credentials_provider = self.credentials_provider.clone();
        let api_url = FluenceLanguageModelProvider::api_url(cx);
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
        let api_url = FluenceLanguageModelProvider::api_url(cx);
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
        let api_url = FluenceLanguageModelProvider::api_url(cx);
        let api_key = self.api_key_state.key(&api_url);
        let extra_headers = FluenceLanguageModelProvider::settings(cx)
            .custom_headers
            .clone();
        cx.spawn(async move |this, cx| {
            let models = list_models(
                http_client.as_ref(),
                &api_url,
                api_key.as_deref(),
                &extra_headers,
            )
            .await?;
            this.update(cx, |this, cx| {
                this.available_models = models;
                cx.notify();
            })
            .map_err(LanguageModelCompletionError::Other)?;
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
            self.available_models = Vec::new();
            self.last_fetch_models_error = None;
        }
    }
}

impl FluenceLanguageModelProvider {
    pub fn new(
        http_client: Arc<dyn HttpClient>,
        credentials_provider: Arc<dyn CredentialsProvider>,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| {
            cx.observe_global::<SettingsStore>({
                let mut last_settings = FluenceLanguageModelProvider::settings(cx).clone();
                move |this: &mut State, cx| {
                    let current_settings = FluenceLanguageModelProvider::settings(cx);
                    if current_settings != &last_settings {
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

    fn settings(cx: &App) -> &FluenceSettings {
        &crate::AllLanguageModelSettings::get_global(cx).fluence
    }

    fn api_url(cx: &App) -> SharedString {
        let api_url = &Self::settings(cx).api_url;
        if api_url.is_empty() {
            API_URL.into()
        } else {
            SharedString::new(api_url.as_str())
        }
    }

    fn default_available_model() -> AvailableModel {
        AvailableModel {
            name: "anthropic/claude-sonnet-5.5".to_string(),
            display_name: Some("Anthropic: Claude Sonnet 5.5".to_string()),
            max_tokens: 1_000_000,
            max_output_tokens: Some(128_000),
            max_completion_tokens: None,
            capabilities: ModelCapabilities {
                tools: true,
                images: true,
                parallel_tool_calls: true,
                prompt_cache_key: false,
                chat_completions: true,
                interleaved_reasoning: true,
                max_tokens_parameter: false,
            },
        }
    }

    /// Every model this provider offers, keyed by id: the default model, then
    /// the fetched catalog, then user settings entries, each overriding the last.
    fn fluence_models(&self, cx: &App) -> BTreeMap<String, AvailableModel> {
        let mut models = BTreeMap::default();

        let default_model = Self::default_available_model();
        models.insert(default_model.name.clone(), default_model);

        for model in self.state.read(cx).available_models.clone() {
            models.insert(model.name.clone(), model);
        }

        for model in &Self::settings(cx).available_models {
            models.insert(model.name.clone(), model.clone());
        }

        models
    }

    fn config(
        &self,
        model: &LanguageModel,
        cx: &App,
    ) -> Result<AvailableModel, LanguageModelCompletionError> {
        self.fluence_models(cx)
            .remove(model.id.0.as_ref())
            .ok_or_else(|| unavailable_error(model))
    }

    fn stream_open_ai(
        &self,
        request_limiter: &RateLimiter,
        request: open_ai::Request,
        cx: &AsyncApp,
    ) -> BoxFuture<
        'static,
        Result<
            futures::stream::BoxStream<
                'static,
                Result<ResponseStreamEvent, LanguageModelCompletionError>,
            >,
            LanguageModelCompletionError,
        >,
    > {
        let http_client = self.http_client.clone();
        let (api_key, api_url, extra_headers) = self.state.read_with(cx, |state, cx| {
            let api_url = FluenceLanguageModelProvider::api_url(cx);
            let extra_headers = FluenceLanguageModelProvider::settings(cx)
                .custom_headers
                .clone();
            (state.api_key_state.key(&api_url), api_url, extra_headers)
        });

        let future = request_limiter.stream(async move {
            let provider = PROVIDER_NAME;
            let Some(api_key) = api_key else {
                return Err(LanguageModelCompletionError::NoApiKey { provider });
            };
            let request = open_ai::stream_completion(
                http_client.as_ref(),
                provider.0.as_str(),
                &api_url,
                &api_key,
                request,
                &extra_headers,
            );
            let response = request.await.map_err(map_open_ai_error)?;
            Ok(response)
        });

        async move { Ok(future.await?.boxed()) }.boxed()
    }
}

impl LanguageModelProviderState for FluenceLanguageModelProvider {
    type ObservableEntity = State;

    fn observable_entity(&self) -> Option<Entity<Self::ObservableEntity>> {
        Some(self.state.clone())
    }
}

impl LanguageModelProvider for FluenceLanguageModelProvider {
    fn id(&self) -> LanguageModelProviderId {
        PROVIDER_ID
    }

    fn name(&self) -> LanguageModelProviderName {
        PROVIDER_NAME
    }

    fn icon(&self) -> IconOrSvg {
        IconOrSvg::Icon(IconName::AiFluence)
    }

    fn default_model(&self, cx: &App) -> Option<LanguageModel> {
        self.fluence_models(cx)
            .get(&Self::default_available_model().name)
            .map(language_model)
    }

    fn default_fast_model(&self, _cx: &App) -> Option<LanguageModel> {
        None
    }

    fn provided_models(&self, cx: &App) -> Vec<LanguageModel> {
        self.fluence_models(cx)
            .values()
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
            API_KEYS_URL.into(),
        )))
    }

    fn set_api_key(&self, api_key: Option<String>, cx: &mut App) -> Task<Result<()>> {
        self.state
            .update(cx, |state, cx| state.set_api_key(api_key, cx))
    }
}

impl LanguageModelClient for FluenceLanguageModelProvider {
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
        let max_tokens_parameter = if config.capabilities.max_tokens_parameter {
            crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxTokens
        } else {
            crate::provider::open_ai::ChatCompletionMaxTokensParameter::MaxCompletionTokens
        };
        let request = match crate::provider::open_ai::into_open_ai(
            request,
            &config.name,
            config.capabilities.parallel_tool_calls,
            config.capabilities.prompt_cache_key,
            config.max_output_tokens.or(config.max_completion_tokens),
            max_tokens_parameter,
            None,
            config.capabilities.interleaved_reasoning,
        ) {
            Ok(request) => request,
            Err(error) => return async move { Err(error.into()) }.boxed(),
        };
        let completions = self.stream_open_ai(&request_limiter, request, cx);
        let executor = cx.background_executor().clone();
        async move {
            let mapper = ChatCompletionEventMapper::new();
            Ok(language_model::stream_in_background(
                mapper.map_stream(completions.await?).boxed(),
                executor,
            ))
        }
        .boxed()
    }
}

fn map_open_ai_error(error: open_ai::RequestError) -> LanguageModelCompletionError {
    match error {
        open_ai::RequestError::HttpResponseError {
            status_code,
            body,
            headers,
            ..
        } => {
            let retry_after = headers
                .get(http::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()?.parse::<u64>().ok())
                .map(std::time::Duration::from_secs);

            LanguageModelCompletionError::from_http_status(
                PROVIDER_NAME,
                status_code,
                extract_error_message(&body),
                retry_after,
            )
        }
        error => error.into(),
    }
}

fn extract_error_message(body: &str) -> String {
    let json = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(json) => json,
        Err(_) => return body.to_string(),
    };

    let message = json
        .get("error")
        .and_then(|value| {
            value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.as_str())
        })
        .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
        .map(ToString::to_string)
        .unwrap_or_else(|| body.to_string());

    clean_error_message(&message)
}

fn clean_error_message(message: &str) -> String {
    let lower = message.to_lowercase();

    if lower.contains("invalid api key") || lower.contains("invalid_api_key") {
        return format!(
            "Authentication failed for Fluence. Check your Fluence API key at {API_KEYS_URL}."
        );
    }

    message.to_string()
}

fn language_model(model: &AvailableModel) -> LanguageModel {
    LanguageModel {
        supports_tools: model.capabilities.tools,
        supports_images: model.capabilities.images,
        tool_choice_support: LanguageModelToolChoiceSupport {
            auto: model.capabilities.tools,
            any: model.capabilities.tools,
            none: true,
        },
        supports_streaming_tools: true,
        supports_split_token_display: true,
        max_output_tokens: model.max_output_tokens.or(model.max_completion_tokens),
        ..LanguageModel::new(
            LanguageModelId::from(model.name.clone()),
            LanguageModelName::from(
                model
                    .display_name
                    .clone()
                    .unwrap_or_else(|| model.name.clone()),
            ),
            PROVIDER_ID,
            PROVIDER_NAME,
            format!("fluence/{}", model.name),
            model.max_tokens,
        )
    }
}

#[derive(Deserialize)]
struct ModelsResponse {
    data: Vec<ApiModel>,
}

#[derive(Deserialize)]
struct ApiProtocolLimit {
    context_length: Option<u64>,
    max_output_tokens: Option<u64>,
}

#[derive(Deserialize)]
struct ApiModelArchitecture {
    #[serde(default)]
    input_modalities: Vec<String>,
}

#[derive(Deserialize)]
struct ApiModel {
    id: String,
    name: Option<String>,
    context_length: Option<u64>,
    max_output_tokens: Option<u64>,
    #[serde(default)]
    protocol_limits: HashMap<String, ApiProtocolLimit>,
    #[serde(default)]
    protocols: Vec<String>,
    tools: Option<bool>,
    reasoning: Option<bool>,
    vision: Option<bool>,
    architecture: Option<ApiModelArchitecture>,
}

fn parse_models_response(body: &str) -> Result<Vec<AvailableModel>, serde_json::Error> {
    let response: ModelsResponse = serde_json::from_str(body)?;

    let mut models = Vec::new();
    for model in response.data {
        let id = model.id.trim();
        if id.is_empty() || id.starts_with('~') {
            continue;
        }
        if !model.protocols.is_empty()
            && !model
                .protocols
                .iter()
                .any(|protocol| protocol == "chat/completions")
        {
            continue;
        }

        let chat_limits = model.protocol_limits.get("chat/completions");
        let max_tokens = chat_limits
            .and_then(|limits| limits.context_length)
            .or(model.context_length)
            .filter(|&value| value > 0)
            .unwrap_or(DEFAULT_CONTEXT_WINDOW);
        let max_output_tokens = chat_limits
            .and_then(|limits| limits.max_output_tokens)
            .or(model.max_output_tokens)
            .filter(|&value| value > 0);
        let supports_tools = model.tools.unwrap_or(true);
        let supports_images = model.vision.unwrap_or_else(|| {
            model.architecture.is_some_and(|architecture| {
                architecture
                    .input_modalities
                    .iter()
                    .any(|modality| modality == "image" || modality.starts_with("image/"))
            })
        });
        let interleaved_reasoning = model.reasoning.unwrap_or(false);

        models.push(AvailableModel {
            name: id.to_string(),
            display_name: model
                .name
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .or_else(|| Some(id.to_string())),
            max_tokens,
            max_output_tokens,
            max_completion_tokens: None,
            capabilities: ModelCapabilities {
                tools: supports_tools,
                images: supports_images,
                parallel_tool_calls: supports_tools,
                prompt_cache_key: false,
                chat_completions: true,
                interleaved_reasoning,
                max_tokens_parameter: false,
            },
        });
    }

    Ok(models)
}

async fn list_models(
    client: &dyn HttpClient,
    api_url: &str,
    api_key: Option<&str>,
    extra_headers: &CustomHeaders,
) -> Result<Vec<AvailableModel>, LanguageModelCompletionError> {
    let base = api_url.trim_end_matches('/');
    let uri = format!("{base}/models");
    let mut request_builder = HttpRequest::builder()
        .method(Method::GET)
        .uri(uri)
        .header("Accept", "application/json");
    if let Some(api_key) = api_key {
        request_builder = request_builder.header("Authorization", format!("Bearer {api_key}"));
    }
    let request = request_builder
        .extra_headers(extra_headers)
        .body(AsyncBody::default())
        .map_err(|error| LanguageModelCompletionError::BuildRequestBody {
            provider: PROVIDER_NAME,
            error,
        })?;
    let host = request.uri().host().unwrap_or(api_url).to_owned();
    let mut response =
        client
            .send(request)
            .await
            .map_err(|error| LanguageModelCompletionError::HttpSend {
                provider: PROVIDER_NAME,
                host,
                error,
            })?;

    let mut body = String::new();
    response
        .body_mut()
        .read_to_string(&mut body)
        .await
        .map_err(|error| LanguageModelCompletionError::ApiReadResponseError {
            provider: PROVIDER_NAME,
            error,
        })?;

    if !response.status().is_success() {
        return Err(LanguageModelCompletionError::from_http_status(
            PROVIDER_NAME,
            response.status(),
            extract_error_message(&body),
            None,
        ));
    }

    parse_models_response(&body).map_err(|error| {
        LanguageModelCompletionError::DeserializeResponse {
            provider: PROVIDER_NAME,
            error,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn parse_models_filters_non_chat_and_prefers_chat_protocol_limits() {
        let payload = r#"{
            "object": "list",
            "data": [
                {
                    "id": "anthropic/claude-sonnet-5.5",
                    "name": "Anthropic: Claude Sonnet 5.5",
                    "context_length": 200000,
                    "max_output_tokens": 64000,
                    "protocol_limits": {
                        "chat/completions": {
                            "context_length": 1000000,
                            "max_output_tokens": 128000
                        }
                    },
                    "protocols": ["chat/completions", "messages"],
                    "tools": true,
                    "reasoning": true
                },
                {
                    "id": "~anthropic/claude-sonnet-5.5",
                    "name": "Rolling alias",
                    "context_length": 1000000,
                    "protocols": ["chat/completions"]
                },
                {
                    "id": "openai/whisper-1",
                    "name": "Audio only",
                    "context_length": 128000,
                    "protocols": ["audio/transcriptions"]
                }
            ]
        }"#;

        let models = parse_models_response(payload).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "anthropic/claude-sonnet-5.5");
        assert_eq!(
            models[0].display_name.as_deref(),
            Some("Anthropic: Claude Sonnet 5.5")
        );
        assert_eq!(models[0].max_tokens, 1_000_000);
        assert_eq!(models[0].max_output_tokens, Some(128_000));
        assert!(models[0].capabilities.tools);
        assert!(models[0].capabilities.interleaved_reasoning);
    }

    #[test]
    fn extract_error_message_rewrites_invalid_api_key() {
        let message = extract_error_message(r#"{"error":{"message":"Invalid API key"}}"#);
        assert!(message.contains(API_KEYS_URL));
    }

    #[gpui::test]
    async fn restart_fetch_models_task_records_error_on_failure(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });

        let http_client = http_client::FakeHttpClient::create(|_request| async move {
            Ok(http_client::Response::builder()
                .status(401)
                .body(AsyncBody::from(r#"{"error":{"message":"invalid key"}}"#))?)
        });
        let provider = cx.update(|cx| {
            FluenceLanguageModelProvider::new(http_client, Arc::new(TestCredentialsProvider), cx)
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
