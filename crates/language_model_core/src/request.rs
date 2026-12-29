use std::sync::Arc;

use collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::role::Role;
use crate::{
    LanguageModelProviderId, LanguageModelToolUse, LanguageModelToolUseId,
    LanguageModelToolUseInput, SharedString,
};

/// Dimensions of a `LanguageModelImage`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ImageSize {
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct LanguageModelImage {
    /// A base64-encoded PNG image.
    pub source: SharedString,
}

impl LanguageModelImage {
    pub fn len(&self) -> usize {
        self.source.len()
    }

    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }

    pub fn empty() -> Self {
        Self { source: "".into() }
    }

    /// Parse Self from a JSON object with case-insensitive field names
    pub fn from_json(obj: &serde_json::Map<String, serde_json::Value>) -> Option<Self> {
        let mut source = None;

        for (k, v) in obj.iter() {
            match k.to_lowercase().as_str() {
                "source" => source = v.as_str(),
                _ => {}
            }
        }

        let source = source?;
        Some(Self {
            source: SharedString::from(source.to_string()),
        })
    }

    pub fn to_base64_url(&self) -> String {
        format!("data:image/png;base64,{}", self.source)
    }
}

impl std::fmt::Debug for LanguageModelImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LanguageModelImage")
            .field("source", &format!("<{} bytes>", self.source.len()))
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct LanguageModelToolResult {
    pub tool_use_id: LanguageModelToolUseId,
    pub tool_name: Arc<str>,
    pub is_error: bool,
    #[serde(with = "tool_result_content_vec")]
    pub content: Vec<LanguageModelToolResultContent>,
    /// The raw tool output, if available, often for debugging or extra state for replay
    pub output: Option<serde_json::Value>,
    /// Deferred tools this result loads for the rest of the conversation. Only
    /// results of a [`LanguageModelToolLoading::Search`] tool set it.
    ///
    /// Providers with native tool search load the named tools that are
    /// deferred in the current request (see
    /// [`LanguageModelRequest::deferred_tool_names`]) and skip the others. They
    /// may not show `content` to the model at all: Anthropic only sends it when
    /// no named tool is deferred, and OpenAI Responses never does. Other
    /// providers send `content` and ignore this, so `content` should describe
    /// the tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loaded_tools: Vec<Arc<str>>,
}

impl LanguageModelToolResult {
    /// Concatenates all `Text` parts of the content, ignoring non-text parts.
    pub fn text_contents(&self) -> String {
        let mut buffer = String::new();
        for part in &self.content {
            if let LanguageModelToolResultContent::Text(text) = part {
                buffer.push_str(text);
            }
        }
        buffer
    }

    /// Returns true when there are no content parts, or every part is empty.
    pub fn is_content_empty(&self) -> bool {
        self.content.iter().all(|part| part.is_empty())
    }

    /// Returns an iterator over all the images presents in the content parts.
    pub fn images(&self) -> impl Iterator<Item = &LanguageModelImage> {
        self.content.iter().filter_map(|part| match part {
            LanguageModelToolResultContent::Image(image) => Some(image),
            _ => None,
        })
    }
}

/// Serde helper that accepts both the legacy single-value shape and the new
/// array shape for `LanguageModelToolResult::content`, and normalizes both to
/// `Vec<LanguageModelToolResultContent>`.
mod tool_result_content_vec {
    use super::LanguageModelToolResultContent;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S>(
        value: &Vec<LanguageModelToolResultContent>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        value.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<Vec<LanguageModelToolResultContent>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value {
            serde_json::Value::Array(items) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        serde_json::from_value::<LanguageModelToolResultContent>(item)
                            .map_err(serde::de::Error::custom)?,
                    );
                }
                Ok(out)
            }
            other => {
                let single = serde_json::from_value::<LanguageModelToolResultContent>(other)
                    .map_err(serde::de::Error::custom)?;
                Ok(vec![single])
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Eq, PartialEq, Hash)]
pub enum LanguageModelToolResultContent {
    Text(Arc<str>),
    Image(LanguageModelImage),
}

impl<'de> Deserialize<'de> for LanguageModelToolResultContent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;

        let value = serde_json::Value::deserialize(deserializer)?;

        // 1. Try as plain string
        if let Ok(text) = serde_json::from_value::<String>(value.clone()) {
            return Ok(Self::Text(Arc::from(text)));
        }

        // 2. Try as object
        if let Some(obj) = value.as_object() {
            fn get_field<'a>(
                obj: &'a serde_json::Map<String, serde_json::Value>,
                field: &str,
            ) -> Option<&'a serde_json::Value> {
                obj.iter()
                    .find(|(k, _)| k.to_lowercase() == field.to_lowercase())
                    .map(|(_, v)| v)
            }

            // Accept wrapped text format: { "type": "text", "text": "..." }
            if let (Some(type_value), Some(text_value)) =
                (get_field(obj, "type"), get_field(obj, "text"))
                && let Some(type_str) = type_value.as_str()
                && type_str.to_lowercase() == "text"
                && let Some(text) = text_value.as_str()
            {
                return Ok(Self::Text(Arc::from(text)));
            }

            // Check for wrapped Text variant: { "text": "..." }
            if let Some((_key, value)) = obj.iter().find(|(k, _)| k.to_lowercase() == "text")
                && obj.len() == 1
            {
                if let Some(text) = value.as_str() {
                    return Ok(Self::Text(Arc::from(text)));
                }
            }

            // Check for wrapped Image variant: { "image": { "source": "...", "size": ... } }
            if let Some((_key, value)) = obj.iter().find(|(k, _)| k.to_lowercase() == "image")
                && obj.len() == 1
            {
                if let Some(image_obj) = value.as_object()
                    && let Some(image) = LanguageModelImage::from_json(image_obj)
                {
                    return Ok(Self::Image(image));
                }
            }

            // Try as direct Image
            if let Some(image) = LanguageModelImage::from_json(obj) {
                return Ok(Self::Image(image));
            }
        }

        Err(D::Error::custom(format!(
            "data did not match any variant of LanguageModelToolResultContent. Expected either a string, \
             an object with 'type': 'text', a wrapped variant like {{\"Text\": \"...\"}}, or an image object. Got: {}",
            serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
        )))
    }
}

impl LanguageModelToolResultContent {
    pub fn to_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Image(_) => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Self::Text(text) => text.chars().all(|c| c.is_whitespace()),
            Self::Image(_) => false,
        }
    }
}

impl From<&str> for LanguageModelToolResultContent {
    fn from(value: &str) -> Self {
        Self::Text(Arc::from(value))
    }
}

impl From<String> for LanguageModelToolResultContent {
    fn from(value: String) -> Self {
        Self::Text(Arc::from(value))
    }
}

impl From<anyhow::Error> for LanguageModelToolResultContent {
    fn from(error: anyhow::Error) -> Self {
        Self::Text(Arc::from(error.to_string()))
    }
}

impl From<LanguageModelImage> for LanguageModelToolResultContent {
    fn from(image: LanguageModelImage) -> Self {
        Self::Image(image)
    }
}

/// The upstream vendor, independent of the route used to reach it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum LanguageModelVendor {
    Anthropic,
    OpenAi,
    Google,
    XAi,
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub enum MessageContent {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    RedactedThinking(String),
    Image(LanguageModelImage),
    ToolUse(LanguageModelToolUse),
    ToolResult(LanguageModelToolResult),
    /// Complete definitions in effect for subsequent assistant messages.
    /// Historical context only; `LanguageModelRequest::tools` governs the next reply.
    ToolSet(Vec<LanguageModelRequestTool>),
    Compaction(CompactedContext),
    /// Captured reasoning selection at this system-message boundary.
    ReasoningEffort {
        model_vendor: LanguageModelVendor,
        effort: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub enum CompactedContext {
    Summary {
        content: Arc<str>,
        /// Opaque state the producing backend needs round-tripped alongside
        /// the summary (e.g. Anthropic's `encrypted_content`). `None` when the
        /// summary stands alone.
        #[serde(default)]
        provider_state: Option<ProviderCompactionState>,
    },
    ProviderState(ProviderCompactionState),
}

/// Opaque context produced by a provider's native compaction mechanism.
///
/// Only the provider identified by `provider_id` may interpret `payload`.
/// `format` lets that provider evolve its representation without exposing it
/// through the shared language model API.
#[derive(Debug, Clone, Serialize, Deserialize, Eq, PartialEq, Hash)]
pub struct ProviderCompactionState {
    provider_id: LanguageModelProviderId,
    format: SharedString,
    payload: Arc<str>,
}

impl ProviderCompactionState {
    pub fn new(
        provider_id: LanguageModelProviderId,
        format: impl Into<SharedString>,
        payload: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            provider_id,
            format: format.into(),
            payload: payload.into(),
        }
    }

    pub fn provider_id(&self) -> &LanguageModelProviderId {
        &self.provider_id
    }

    pub fn format(&self) -> &str {
        &self.format
    }

    pub fn payload(&self) -> &str {
        &self.payload
    }
}

impl MessageContent {
    pub fn is_empty(&self) -> bool {
        match self {
            MessageContent::Text(text) => text.chars().all(|c| c.is_whitespace()),
            MessageContent::Thinking { text, signature } => {
                signature.is_none() && text.chars().all(|c| c.is_whitespace())
            }
            MessageContent::ToolResult(tool_result) => tool_result.is_content_empty(),
            MessageContent::ReasoningEffort { .. } | MessageContent::ToolSet(_) => true,
            MessageContent::RedactedThinking(_)
            | MessageContent::ToolUse(_)
            | MessageContent::Image(_)
            | MessageContent::Compaction(_) => false,
        }
    }
}

impl From<String> for MessageContent {
    fn from(value: String) -> Self {
        MessageContent::Text(value)
    }
}

impl From<&str> for MessageContent {
    fn from(value: &str) -> Self {
        MessageContent::Text(value.to_string())
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq, Hash)]
pub struct LanguageModelRequestMessage {
    /// Leading system messages form the initial prompt; later ones update the conversation.
    ///
    /// Supporting providers preserve later system messages at their position.
    /// Other providers may flatten them into the initial instructions.
    pub role: Role,
    pub content: Vec<MessageContent>,
    pub cache: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_details: Option<Arc<serde_json::Value>>,
}

impl LanguageModelRequestMessage {
    pub fn string_contents(&self) -> String {
        let mut buffer = String::new();
        for content in &self.content {
            match content {
                MessageContent::Text(text) => {
                    buffer.push_str(text);
                }
                MessageContent::Thinking { text, .. } => {
                    buffer.push_str(text);
                }
                MessageContent::ToolResult(tool_result) => {
                    for part in &tool_result.content {
                        if let LanguageModelToolResultContent::Text(text) = part {
                            buffer.push_str(text);
                        }
                    }
                }
                MessageContent::RedactedThinking(_)
                | MessageContent::ToolUse(_)
                | MessageContent::Image(_)
                | MessageContent::ToolSet(_)
                | MessageContent::ReasoningEffort { .. }
                | MessageContent::Compaction(_) => {}
            }
        }
        buffer
    }

    pub fn contents_empty(&self) -> bool {
        self.content.iter().all(|content| content.is_empty())
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub struct LanguageModelRequestTool {
    pub name: String,
    pub description: String,
    pub input: LanguageModelRequestToolInput,
    #[serde(default)]
    pub loading: LanguageModelToolLoading,
}

/// When a tool's definition reaches the model.
///
/// Converters with native tool search act on this without checking the model,
/// so callers should use [`Self::Deferred`] and [`Self::Search`] only for
/// models whose `supports_tool_search` is set. Other converters send every tool
/// up front, with a [`Self::Search`] tool as an ordinary function.
#[derive(Debug, Default, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguageModelToolLoading {
    /// The definition is part of every request.
    #[default]
    Eager,
    /// The definition stays out of the prompt until a search result lists the
    /// tool in [`LanguageModelToolResult::loaded_tools`]. Without a
    /// [`Self::Search`] tool in the request, nothing could load it, so it is
    /// sent up front like [`Self::Eager`].
    Deferred,
    /// The function the model calls to find and load deferred tools. A
    /// request has at most one.
    Search,
}

impl LanguageModelRequestTool {
    pub fn function(
        name: String,
        description: String,
        input_schema: serde_json::Value,
        use_input_streaming: bool,
    ) -> Self {
        Self {
            name,
            description,
            input: LanguageModelRequestToolInput::Function {
                input_schema,
                use_input_streaming,
            },
            loading: LanguageModelToolLoading::Eager,
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub enum LanguageModelRequestToolInput {
    Function {
        input_schema: serde_json::Value,
        use_input_streaming: bool,
    },
    Custom {
        format: Option<LanguageModelCustomToolFormat>,
    },
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Serialize, Deserialize)]
pub enum LanguageModelCustomToolFormat {
    Text,
    Grammar {
        syntax: LanguageModelCustomToolGrammarSyntax,
        definition: String,
    },
}

#[derive(Debug, PartialEq, Eq, Hash, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LanguageModelCustomToolGrammarSyntax {
    Lark,
    Regex,
}

#[derive(Debug, PartialEq, Hash, Clone, Serialize, Deserialize)]
pub enum LanguageModelToolChoice {
    Auto,
    Any,
    None,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionIntent {
    UserPrompt,
    Subagent,
    #[serde(alias = "create_file", alias = "edit_file")]
    ToolResults,
    ThreadSummarization,
    ThreadContextSummarization,
    // Older serialized requests can still contain the two inline assistant intents.
    InlineAssist,
    TerminalInlineAssist,
    GenerateGitCommitMessage,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct LanguageModelRequest {
    pub thread_id: Option<String>,
    /// Provider cache affinity, independent of conversation and transport session identity.
    ///
    /// Supporting providers fall back to `thread_id` when absent for legacy callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    pub prompt_id: Option<String>,
    pub intent: Option<CompletionIntent>,
    pub messages: Vec<LanguageModelRequestMessage>,
    /// Complete set available for the next reply, independent of historical snapshots.
    pub tools: Vec<LanguageModelRequestTool>,
    pub tool_choice: Option<LanguageModelToolChoice>,
    pub stop: Vec<String>,
    pub temperature: Option<f32>,
    pub thinking_allowed: bool,
    pub thinking_effort: Option<String>,
    pub speed: Option<Speed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_at_tokens: Option<u64>,
    /// An output-token ceiling, including reasoning tokens where the provider counts them.
    ///
    /// Providers must forward this limit (clamped to a known model maximum), or reject
    /// capped requests when unsupported. `None` preserves the provider's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
}

/// A complete set at a reply boundary, in declaration order.
pub struct ToolSnapshot<'a> {
    pub before_message: usize,
    pub tools: &'a [LanguageModelRequestTool],
    pub by_name: HashMap<&'a str, &'a LanguageModelRequestTool>,
}

impl<'a> ToolSnapshot<'a> {
    /// Newly active or redefined tools, including tools returning after a gap.
    pub fn additions_since(
        &self,
        previous: &Self,
    ) -> impl Iterator<Item = &'a LanguageModelRequestTool> {
        self.tools
            .iter()
            .filter(|tool| previous.by_name.get(tool.name.as_str()) != Some(tool))
    }
}

/// The latest run of tool sets compatible with the live search catalog.
///
/// The index is the message before which the set takes effect (`messages.len()`
/// for the next reply). A retry can leave several captures with no intervening
/// answer. Only the last one before an answer matters, and a trailing capture
/// never overrides the live set. Returns an empty list when no update is needed
/// or the changes cannot be replayed.
pub fn tool_snapshots(request: &LanguageModelRequest) -> Vec<ToolSnapshot<'_>> {
    let non_eager =
        |tool: &&LanguageModelRequestTool| tool.loading != LanguageModelToolLoading::Eager;
    let mut snapshots = Vec::new();
    let mut pending = None;
    let mut after_user = false;
    for (index, message) in request.messages.iter().enumerate() {
        match message.role {
            Role::System => {
                for content in &message.content {
                    if let MessageContent::ToolSet(tools) = content {
                        pending = Some(tools.as_slice());
                    }
                }
            }
            Role::User => after_user = !message.contents_empty(),
            Role::Assistant => {
                if let Some(tools) = pending.take() {
                    // Search results refer to deferred definitions by name. A catalog
                    // change resets the prefix, but later eager changes can still replay.
                    if tools
                        .iter()
                        .filter(non_eager)
                        .eq(request.tools.iter().filter(non_eager))
                    {
                        snapshots.push((index, tools, after_user));
                    } else {
                        snapshots.clear();
                    }
                }
                after_user = false;
            }
        }
    }
    snapshots.push((request.messages.len(), request.tools.as_slice(), after_user));
    snapshots.dedup_by(|left, right| left.1 == right.1);
    if snapshots.len() < 2 {
        return Vec::new();
    }
    let mut history = Vec::with_capacity(snapshots.len());
    for (before_message, tools, after_user) in snapshots {
        // Neither API accepts an update between partial assistant replies.
        let by_name: HashMap<_, _> = tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool))
            .collect();
        if !after_user || by_name.len() != tools.len() {
            return Vec::new();
        }
        history.push(ToolSnapshot {
            before_message,
            tools,
            by_name,
        });
    }
    history
}

impl LanguageModelRequest {
    /// Combines the request's output limit with the model's output limit.
    pub fn effective_max_output_tokens(&self, model_maximum: Option<u64>) -> Option<u64> {
        match (self.max_output_tokens, model_maximum) {
            (Some(request), Some(model)) => Some(request.min(model)),
            (request, model) => request.or(model),
        }
    }

    /// The name of the request's [`LanguageModelToolLoading::Search`] tool, if any.
    pub fn tool_search_tool_name(&self) -> Option<&str> {
        self.tools
            .iter()
            .find(|tool| tool.loading == LanguageModelToolLoading::Search)
            .map(|tool| tool.name.as_str())
    }

    /// The tools a tool search can load: the [`LanguageModelToolLoading::Deferred`]
    /// tools, or none when the request has no [`LanguageModelToolLoading::Search`] tool.
    pub fn deferred_tool_names(&self) -> HashSet<String> {
        if self.tool_search_tool_name().is_none() {
            return HashSet::default();
        }
        self.tools
            .iter()
            .filter(|tool| tool.loading == LanguageModelToolLoading::Deferred)
            .map(|tool| tool.name.clone())
            .collect()
    }

    pub fn contains_custom_tool_input(&self) -> bool {
        self.tools
            .iter()
            .any(|tool| matches!(tool.input, LanguageModelRequestToolInput::Custom { .. }))
            || self.messages.iter().any(|message| {
                message.content.iter().any(|content| {
                    matches!(
                        content,
                        MessageContent::ToolUse(LanguageModelToolUse {
                            input: LanguageModelToolUseInput::Text(_),
                            ..
                        })
                    )
                })
            })
    }
}

#[derive(
    Clone, Copy, Default, Debug, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Speed {
    #[default]
    Standard,
    Fast,
    Ultrafast,
}

impl Speed {
    pub fn toggle(self) -> Self {
        match self {
            Speed::Standard => Speed::Fast,
            Speed::Fast | Speed::Ultrafast => Speed::Standard,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_snapshots_restart_after_the_last_search_catalog_change() {
        use LanguageModelToolLoading::{Deferred, Eager, Search};

        let tool = |name: &str, loading| LanguageModelRequestTool {
            loading,
            ..LanguageModelRequestTool::function(
                name.into(),
                name.into(),
                serde_json::json!({"type": "object"}),
                false,
            )
        };
        let message = |role, content| LanguageModelRequestMessage {
            role,
            content: vec![content],
            cache: false,
            reasoning_details: None,
        };
        let catalog = vec![tool("tool_search", Search), tool("fetch", Deferred)];
        for changed in [Search, Deferred] {
            let mut other = catalog.clone();
            for tool in &mut other {
                if tool.loading == changed {
                    tool.description = "Updated".into();
                }
            }
            let mut request = LanguageModelRequest {
                tools: catalog.clone(),
                ..Default::default()
            };
            // Returning to the original catalog must not join two separate runs.
            for tools in [catalog.clone(), other, catalog.clone()] {
                request.messages.extend([
                    message(Role::User, "Continue".into()),
                    message(Role::System, MessageContent::ToolSet(tools)),
                    message(Role::Assistant, "Done".into()),
                ]);
            }
            request.messages.push(message(Role::User, "Read".into()));
            assert!(tool_snapshots(&request).is_empty());

            request.tools.push(tool("read", Eager));
            let history = tool_snapshots(&request);
            assert_eq!(
                history
                    .iter()
                    .map(|snapshot| (snapshot.before_message, snapshot.tools))
                    .collect::<Vec<_>>(),
                [(8, catalog.as_slice()), (10, request.tools.as_slice())]
            );
        }
    }

    #[test]
    fn legacy_file_tool_intents_deserialize_as_tool_results() -> serde_json::Result<()> {
        let mut serialized = serde_json::to_value(LanguageModelRequest::default())?;
        for intent in ["create_file", "edit_file"] {
            serialized["intent"] = intent.into();
            let request: LanguageModelRequest = serde_json::from_value(serialized.clone())?;
            assert_eq!(request.intent, Some(CompletionIntent::ToolResults));
            assert_eq!(serde_json::to_value(request)?["intent"], "tool_results");
        }
        Ok(())
    }

    #[test]
    fn request_prompt_cache_key_serialization() -> serde_json::Result<()> {
        let request = LanguageModelRequest {
            thread_id: Some("thread".into()),
            ..Default::default()
        };
        let mut serialized = serde_json::to_value(&request)?;
        assert!(serialized.get("prompt_cache_key").is_none());
        assert_eq!(
            serde_json::from_value::<LanguageModelRequest>(serialized.clone())?,
            request
        );

        serialized["prompt_cache_key"] = serde_json::json!("cache-affinity");
        let explicit: LanguageModelRequest = serde_json::from_value(serialized.clone())?;
        assert_eq!(explicit.prompt_cache_key.as_deref(), Some("cache-affinity"));
        assert_eq!(explicit.thread_id, request.thread_id);
        assert_eq!(serde_json::to_value(explicit)?, serialized);

        serialized["prompt_cache_key"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<LanguageModelRequest>(serialized)?,
            request
        );
        Ok(())
    }

    #[test]
    fn request_output_limit_serialization() -> serde_json::Result<()> {
        let request = LanguageModelRequest::default();
        let mut serialized = serde_json::to_value(&request)?;
        assert!(serialized.get("max_output_tokens").is_none());
        assert_eq!(
            serde_json::from_value::<LanguageModelRequest>(serialized.clone())?,
            request
        );

        serialized["max_output_tokens"] = serde_json::json!(1024);
        let capped: LanguageModelRequest = serde_json::from_value(serialized.clone())?;
        assert_eq!(capped.max_output_tokens, Some(1024));
        assert_eq!(serde_json::to_value(capped)?, serialized);

        serialized["max_output_tokens"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<LanguageModelRequest>(serialized)?,
            request
        );
        Ok(())
    }

    #[test]
    fn test_language_model_tool_result_content_deserialization() {
        // Test plain string
        let json = serde_json::json!("hello world");
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        assert_eq!(
            content,
            LanguageModelToolResultContent::Text(Arc::from("hello world"))
        );

        // Test wrapped text format: { "type": "text", "text": "..." }
        let json = serde_json::json!({"type": "text", "text": "hello"});
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        assert_eq!(
            content,
            LanguageModelToolResultContent::Text(Arc::from("hello"))
        );

        // Test single-field text object: { "text": "..." }
        let json = serde_json::json!({"text": "hello"});
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        assert_eq!(
            content,
            LanguageModelToolResultContent::Text(Arc::from("hello"))
        );

        // Test case-insensitive type field
        let json = serde_json::json!({"Type": "Text", "Text": "hello"});
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        assert_eq!(
            content,
            LanguageModelToolResultContent::Text(Arc::from("hello"))
        );

        // Test image object
        let json = serde_json::json!({
            "source": "base64encodedimagedata",
        });
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        match content {
            LanguageModelToolResultContent::Image(image) => {
                assert_eq!(image.source.as_ref(), "base64encodedimagedata");
            }
            _ => panic!("Expected Image variant"),
        }

        // Test wrapped image: { "image": { "source": "...", "size": ... } }
        let json = serde_json::json!({
            "image": {
                "source": "wrappedimagedata",
            }
        });
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        match content {
            LanguageModelToolResultContent::Image(image) => {
                assert_eq!(image.source.as_ref(), "wrappedimagedata");
            }
            _ => panic!("Expected Image variant"),
        }

        // Test case insensitive
        let json = serde_json::json!({
            "Source": "caseinsensitive",
        });
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        match content {
            LanguageModelToolResultContent::Image(image) => {
                assert_eq!(image.source.as_ref(), "caseinsensitive");
            }
            _ => panic!("Expected Image variant"),
        }

        // Test direct image object
        let json = serde_json::json!({
            "source": "directimage",
        });
        let content: LanguageModelToolResultContent = serde_json::from_value(json).unwrap();
        match content {
            LanguageModelToolResultContent::Image(image) => {
                assert_eq!(image.source.as_ref(), "directimage");
            }
            _ => panic!("Expected Image variant"),
        }
    }

    #[test]
    fn test_language_model_tool_result_content_vec_deserialization() {
        // Legacy single-value shape is normalized to a Vec.
        let json = serde_json::json!({
            "tool_use_id": "abc",
            "tool_name": "echo",
            "is_error": false,
            "content": "hello",
            "output": null,
        });
        let result: LanguageModelToolResult = serde_json::from_value(json).unwrap();
        assert_eq!(
            result.content,
            vec![LanguageModelToolResultContent::Text(Arc::from("hello"))]
        );

        // Legacy wrapped single-value shape also works.
        let json = serde_json::json!({
            "tool_use_id": "abc",
            "tool_name": "echo",
            "is_error": false,
            "content": {"type": "text", "text": "hello"},
            "output": null,
        });
        let result: LanguageModelToolResult = serde_json::from_value(json).unwrap();
        assert_eq!(
            result.content,
            vec![LanguageModelToolResultContent::Text(Arc::from("hello"))]
        );

        // New array shape with text + image deserializes into a Vec.
        let json = serde_json::json!({
            "tool_use_id": "abc",
            "tool_name": "echo",
            "is_error": false,
            "content": [
                {"type": "text", "text": "foo"},
                {"source": "data", "size": {"width": 1, "height": 2}}
            ],
            "output": null,
        });
        let result: LanguageModelToolResult = serde_json::from_value(json).unwrap();
        assert_eq!(result.content.len(), 2);
        assert_eq!(
            result.content[0],
            LanguageModelToolResultContent::Text(Arc::from("foo"))
        );
        match &result.content[1] {
            LanguageModelToolResultContent::Image(image) => {
                assert_eq!(image.source.as_ref(), "data");
            }
            _ => panic!("Expected Image variant"),
        }

        // Round-tripping preserves multi-part content.
        let roundtripped: LanguageModelToolResult =
            serde_json::from_value(serde_json::to_value(&result).unwrap()).unwrap();
        assert_eq!(roundtripped, result);
    }

    #[test]
    fn test_string_contents_includes_all_tool_result_text_parts() {
        let tool_result = LanguageModelToolResult {
            tool_use_id: LanguageModelToolUseId::from("id".to_string()),
            tool_name: Arc::from("tool"),
            is_error: false,
            content: vec![
                LanguageModelToolResultContent::Text(Arc::from("first ")),
                LanguageModelToolResultContent::Image(LanguageModelImage::empty()),
                LanguageModelToolResultContent::Text(Arc::from("second")),
            ],
            output: None,
            loaded_tools: Vec::new(),
        };
        let message = LanguageModelRequestMessage {
            role: Role::User,
            content: vec![
                MessageContent::Text("prefix ".to_string()),
                MessageContent::ToolResult(tool_result),
                MessageContent::Text(" suffix".to_string()),
            ],
            cache: false,
            reasoning_details: None,
        };
        assert_eq!(message.string_contents(), "prefix first second suffix");
    }
}
