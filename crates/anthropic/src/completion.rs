use anyhow::{Result, anyhow};
use collections::{HashMap, HashSet};
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use language_model_core::{
    CompactedContext, CompactionUpdate, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelProviderId, LanguageModelProviderName, LanguageModelRequest,
    LanguageModelRequestTool, LanguageModelRequestToolInput, LanguageModelToolChoice,
    LanguageModelToolResultContent, LanguageModelToolUse, LanguageModelToolUseInput,
    LanguageModelVendor, MessageContent, ProviderCompactionState, Role, SharedString, StopReason,
    TokenUsage, ToolSnapshot,
    util::{fix_streamed_json, parse_tool_arguments},
};
use sha2::{Digest as _, Sha256};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;

use crate::{
    AdaptiveThinkingDisplay, AnthropicError, AnthropicModelMode, CacheControl, CacheControlType,
    CacheTtl, CompactionTrigger, ContentDelta, ContextManagement, ContextManagementEdit, Event,
    ImageSource, Message, PrefixMismatchBehavior, RequestContent, ResponseContent,
    StringOrContents, Thinking, ThinkingBlockBinding, Tool, ToolChoice, ToolResultContent,
    ToolResultPart, Usage, completion_error_from_anthropic, completion_error_from_anthropic_api,
};

pub const COMPACTION_STATE_FORMAT: &str = "anthropic.messages.encrypted-content.v1";

/// Packages a compaction block's opaque `encrypted_content` into provider
/// state owned by `owner`.
///
/// Anthropic requires the metadata to be round-tripped verbatim, and only the
/// backend whose infrastructure produced it can make sense of it. The owner
/// recorded here is what [`provider_compaction_encrypted_content`] later
/// compares against, so it must identify that backend, not merely the wire
/// protocol.
pub fn provider_compaction_state_from_encrypted_content(
    owner: LanguageModelProviderId,
    encrypted_content: impl Into<Arc<str>>,
) -> ProviderCompactionState {
    ProviderCompactionState::new(
        owner,
        SharedString::new_static(COMPACTION_STATE_FORMAT),
        encrypted_content,
    )
}

/// Recovers the `encrypted_content` to round-trip from `state` if it is owned
/// by `owner`, or `None` when the state belongs to a different backend and the
/// summary should be replayed without it.
pub fn provider_compaction_encrypted_content(
    state: &ProviderCompactionState,
    owner: &LanguageModelProviderId,
) -> Result<Option<Arc<str>>> {
    if state.provider_id() != owner {
        return Ok(None);
    }
    if state.format() != COMPACTION_STATE_FORMAT {
        return Err(anyhow!(
            "unsupported Anthropic compaction state format: {}",
            state.format()
        ));
    }
    Ok(Some(state.payload().into()))
}

/// Collects one paused compaction stream into replacement context and usage.
///
/// # Errors
///
/// Returns an error when the stream fails, ends without finalized replacement
/// context, or reports that the provider abandoned compaction.
pub async fn collect_compaction_result(
    mut stream: BoxStream<
        'static,
        Result<LanguageModelCompletionEvent, LanguageModelCompletionError>,
    >,
    provider_name: LanguageModelProviderName,
) -> Result<(CompactedContext, TokenUsage), LanguageModelCompletionError> {
    let mut context = None;
    let mut usage = TokenUsage::default();
    while let Some(event) = stream.next().await {
        match event? {
            LanguageModelCompletionEvent::Compaction(CompactionUpdate::Finished(
                compacted_context,
            )) => {
                context = Some(compacted_context);
            }
            LanguageModelCompletionEvent::Compaction(CompactionUpdate::Failed) => {
                return Err(LanguageModelCompletionError::Other(anyhow!(
                    "{provider_name} abandoned compaction without producing replacement context"
                )));
            }
            LanguageModelCompletionEvent::UsageUpdate(updated_usage) => {
                usage = updated_usage;
            }
            LanguageModelCompletionEvent::Stop(_) => {
                return context.map(|context| (context, usage)).ok_or(
                    LanguageModelCompletionError::StreamEndedUnexpectedly {
                        provider: provider_name,
                    },
                );
            }
            LanguageModelCompletionEvent::Queued { .. }
            | LanguageModelCompletionEvent::Started
            | LanguageModelCompletionEvent::Text(_)
            | LanguageModelCompletionEvent::Thinking { .. }
            | LanguageModelCompletionEvent::RedactedThinking { .. }
            | LanguageModelCompletionEvent::ToolUse(_)
            | LanguageModelCompletionEvent::ToolUseJsonParseError { .. }
            | LanguageModelCompletionEvent::StartMessage { .. }
            | LanguageModelCompletionEvent::ReasoningDetails(_)
            | LanguageModelCompletionEvent::InputTransformations(_)
            | LanguageModelCompletionEvent::Compaction(CompactionUpdate::Started)
            | LanguageModelCompletionEvent::Compaction(CompactionUpdate::SummaryDelta(_)) => {}
        }
    }

    Err(LanguageModelCompletionError::StreamEndedUnexpectedly {
        provider: provider_name,
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnthropicPromptCacheMode {
    Disabled,
    Legacy,
    #[default]
    Automatic,
}

fn set_cache_control(content: &mut RequestContent, cache_control: Option<CacheControl>) -> bool {
    match content {
        RequestContent::RedactedThinking { .. }
        | RequestContent::ToolAddition { .. }
        | RequestContent::ToolRemoval { .. } => false,
        RequestContent::Text {
            cache_control: target,
            ..
        }
        | RequestContent::Thinking {
            cache_control: target,
            ..
        }
        | RequestContent::Image {
            cache_control: target,
            ..
        }
        | RequestContent::ToolUse {
            cache_control: target,
            ..
        }
        | RequestContent::ToolResult {
            cache_control: target,
            ..
        }
        | RequestContent::Compaction {
            cache_control: target,
            ..
        } => {
            *target = cache_control;
            true
        }
    }
}

fn mark_last_cacheable_content(content: &mut [RequestContent], cache_control: CacheControl) {
    for content in content.iter_mut().rev() {
        if set_cache_control(content, Some(cache_control)) {
            break;
        }
    }
}

fn to_anthropic_content(
    content: MessageContent,
    compaction_state_owner: &LanguageModelProviderId,
    deferred_tools: &HashSet<String>,
) -> Result<Option<RequestContent>> {
    match content {
        MessageContent::Text(text) => {
            let text = if text.chars().last().is_some_and(|c| c.is_whitespace()) {
                text.trim_end().to_string()
            } else {
                text
            };
            if !text.is_empty() {
                Ok(Some(RequestContent::Text {
                    text,
                    cache_control: None,
                }))
            } else {
                Ok(None)
            }
        }
        MessageContent::Thinking {
            text: thinking,
            signature,
        } => {
            if let Some(signature) = signature {
                Ok(Some(RequestContent::Thinking {
                    thinking,
                    signature,
                    cache_control: None,
                }))
            } else {
                Ok(None)
            }
        }
        MessageContent::RedactedThinking(data) => {
            if !data.is_empty() {
                Ok(Some(RequestContent::RedactedThinking { data }))
            } else {
                Ok(None)
            }
        }
        MessageContent::Image(image) => Ok(Some(RequestContent::Image {
            source: ImageSource {
                source_type: "base64".to_string(),
                media_type: "image/png".to_string(),
                data: image.source.to_string(),
            },
            cache_control: None,
        })),
        MessageContent::ToolUse(tool_use) => match tool_use.input {
            LanguageModelToolUseInput::Json(input) => Ok(Some(RequestContent::ToolUse {
                id: tool_use.id.to_string(),
                name: tool_use.name.to_string(),
                input,
                cache_control: None,
            })),
            LanguageModelToolUseInput::Text(_) => Err(anyhow::anyhow!(
                "Anthropic does not support custom tool calls"
            )),
        },
        MessageContent::ToolResult(tool_result) => {
            // A reference to a tool that is not deferred in this request is
            // rejected, so references to removed or eager tools are skipped.
            let tool_references: Vec<_> = tool_result
                .loaded_tools
                .iter()
                .filter(|tool_name| deferred_tools.contains(&***tool_name))
                .map(|tool_name| ToolResultPart::ToolReference {
                    tool_name: tool_name.to_string(),
                })
                .collect();
            let content = match tool_result.content.as_slice() {
                // Anthropic rejects a tool result that mixes `tool_reference`
                // blocks with any other content.
                _ if !tool_references.is_empty() => ToolResultContent::Multipart(tool_references),
                [LanguageModelToolResultContent::Text(text)] => {
                    ToolResultContent::Plain(text.to_string())
                }
                _ => {
                    let parts = tool_result
                        .content
                        .into_iter()
                        .map(|part| match part {
                            LanguageModelToolResultContent::Text(text) => ToolResultPart::Text {
                                text: text.to_string(),
                            },
                            LanguageModelToolResultContent::Image(image) => ToolResultPart::Image {
                                source: ImageSource {
                                    source_type: "base64".to_string(),
                                    media_type: "image/png".to_string(),
                                    data: image.source.to_string(),
                                },
                            },
                        })
                        .collect();
                    ToolResultContent::Multipart(parts)
                }
            };
            Ok(Some(RequestContent::ToolResult {
                tool_use_id: tool_result.tool_use_id.to_string(),
                is_error: tool_result.is_error,
                content,
                cache_control: None,
            }))
        }
        MessageContent::Compaction(CompactedContext::Summary {
            content,
            provider_state,
        }) => {
            let encrypted_content = match &provider_state {
                Some(state) => {
                    provider_compaction_encrypted_content(state, compaction_state_owner)?
                }
                None => None,
            };
            Ok(Some(RequestContent::Compaction {
                content: Some(content),
                encrypted_content,
                cache_control: None,
            }))
        }
        MessageContent::Compaction(CompactedContext::ProviderState(_))
        | MessageContent::ToolSet(_)
        | MessageContent::ReasoningEffort { .. } => Ok(None),
    }
}

fn request_tool(
    tool: language_model_core::LanguageModelRequestTool,
    defer_loading: bool,
) -> Result<Tool> {
    let LanguageModelRequestToolInput::Function {
        input_schema,
        use_input_streaming,
    } = tool.input
    else {
        anyhow::bail!("Anthropic does not support custom tools")
    };
    Ok(Tool {
        name: tool.name,
        description: tool.description,
        input_schema,
        eager_input_streaming: use_input_streaming,
        defer_loading,
        cache_control: None,
    })
}

fn inline_snapshots<'a>(request: &'a LanguageModelRequest, model: &str) -> Vec<ToolSnapshot<'a>> {
    if !crate::supports_mid_conversation_system_messages(model) {
        return Vec::new();
    }
    let snapshots = language_model_core::tool_snapshots(request);
    if snapshots
        .iter()
        .flat_map(|snapshot| snapshot.tools)
        .any(|tool| matches!(tool.input, LanguageModelRequestToolInput::Custom { .. }))
    {
        return Vec::new();
    }
    snapshots
}

/// The definitions in the cache prefix, before any inline updates.
pub fn prefix_tools<'a>(
    request: &'a LanguageModelRequest,
    model: &str,
) -> &'a [LanguageModelRequestTool] {
    inline_snapshots(request, model)
        .first()
        .map_or(&request.tools, |initial| initial.tools)
}

fn inline_tools(
    request: &mut LanguageModelRequest,
    model: &str,
) -> Result<HashMap<usize, Message>> {
    use crate::ToolDeclaration::{ToolDefinition, ToolReference};
    let snapshots = inline_snapshots(request, model);
    let Some(initial) = snapshots.first() else {
        return Ok(HashMap::default());
    };

    // A removed tool can be restored by reference until its definition changes.
    let mut declared = initial.by_name.clone();
    let mut updates = HashMap::default();
    for [previous, snapshot] in snapshots.array_windows() {
        let mut content = Vec::new();
        for tool in previous.tools {
            if !snapshot.by_name.contains_key(tool.name.as_str()) {
                content.push(RequestContent::ToolRemoval {
                    tool: ToolReference {
                        name: tool.name.clone(),
                    },
                });
            }
        }
        for tool in snapshot.additions_since(previous) {
            let declaration = if declared.insert(&tool.name, tool) == Some(tool) {
                ToolReference {
                    name: tool.name.clone(),
                }
            } else {
                ToolDefinition {
                    definition: request_tool(tool.clone(), false)?,
                }
            };
            content.push(RequestContent::ToolAddition { tool: declaration });
        }
        if !content.is_empty() {
            updates.insert(
                snapshot.before_message,
                Message {
                    role: crate::Role::System,
                    content,
                    output_config: None,
                },
            );
        }
    }
    request.tools = initial.tools.to_vec();
    Ok(updates)
}

pub fn into_anthropic(
    mut request: LanguageModelRequest,
    model: String,
    default_temperature: f32,
    max_output_tokens: u64,
    mode: AnthropicModelMode,
    thinking_types: Option<&crate::ThinkingTypes>,
    allows_per_message_effort: bool,
    cache_mode: AnthropicPromptCacheMode,
    compaction_state_owner: &LanguageModelProviderId,
) -> Result<crate::Request> {
    let mode = if let Some(types) = thinking_types {
        if types.adaptive.supported {
            AnthropicModelMode::AdaptiveThinking
        } else if types.enabled.supported {
            match mode {
                AnthropicModelMode::Thinking { .. } => mode,
                _ => AnthropicModelMode::Thinking {
                    budget_tokens: Some(4_096),
                },
            }
        } else {
            AnthropicModelMode::Default
        }
    } else if crate::requires_adaptive_thinking(&model) {
        AnthropicModelMode::AdaptiveThinking
    } else {
        mode
    };
    let max_output_tokens = request
        .max_output_tokens
        .map_or(max_output_tokens, |limit| limit.min(max_output_tokens));
    let mut new_messages: Vec<Message> = Vec::new();
    let mut pending_system_updates: Vec<Message> = Vec::new();
    let mut system_message = String::new();
    let mut any_message_wants_cache = false;
    let supports_system_updates = crate::supports_mid_conversation_system_messages(&model);

    let opt_out = if request.thinking_allowed {
        None
    } else if let Some(types) = thinking_types
        && (types.disabled.is_some() || types.between_tools.is_some())
    {
        if types.disabled.as_ref().is_some_and(|mode| mode.supported) {
            Some(Thinking::Disabled)
        } else if types
            .between_tools
            .as_ref()
            .is_some_and(|mode| mode.supported)
        {
            Some(Thinking::BetweenTools)
        } else {
            None
        }
    } else {
        crate::thinking_opt_out_fallback(&model)
    };
    let between_tools = matches!(opt_out, Some(Thinking::BetweenTools));
    let replay_effort = allows_per_message_effort
        && crate::supports_per_message_effort(&model)
        && (request.thinking_allowed || between_tools)
        && matches!(mode, AnthropicModelMode::AdaptiveThinking);
    let mut baseline_effort = None;
    let mut effective_effort = None;
    let mut tool_updates = inline_tools(&mut request, &model)?;
    let deferred_tools = request.deferred_tool_names();
    let end = request.messages.len();
    for (index, message) in request.messages.into_iter().enumerate() {
        match message.role {
            Role::User | Role::Assistant => {
                if let Some(update) = tool_updates.remove(&index) {
                    pending_system_updates.push(update);
                }
                if message.contents_empty() {
                    continue;
                }
                any_message_wants_cache |= message.cache;
                let mut anthropic_message_content = Vec::new();
                for content in message.content {
                    if let Some(content) =
                        to_anthropic_content(content, compaction_state_owner, &deferred_tools)?
                    {
                        anthropic_message_content.push(content);
                    }
                }
                let anthropic_role = match message.role {
                    Role::User => crate::Role::User,
                    Role::Assistant => crate::Role::Assistant,
                    Role::System => unreachable!("System role should never occur here"),
                };
                if anthropic_message_content.is_empty() {
                    continue;
                }

                // A section with text must precede an assistant message or
                // end the array. Only flush after conversion: an assistant
                // turn with just unsigned thinking can disappear here.
                if anthropic_role == crate::Role::Assistant
                    || pending_system_updates
                        .iter()
                        .all(|message| message.content.is_empty())
                {
                    new_messages.append(&mut pending_system_updates);
                }

                if cache_mode == AnthropicPromptCacheMode::Legacy && message.cache {
                    mark_last_cacheable_content(
                        &mut anthropic_message_content,
                        CacheControl {
                            cache_type: CacheControlType::Ephemeral,
                            ttl: None,
                        },
                    );
                }

                if let Some(last_message) = new_messages.last_mut()
                    && last_message.role == anthropic_role
                {
                    last_message.content.extend(anthropic_message_content);
                    continue;
                }

                new_messages.push(Message {
                    role: anthropic_role,
                    content: anthropic_message_content,
                    output_config: None,
                });
            }
            Role::System => {
                if !supports_system_updates || new_messages.is_empty() {
                    if !message.contents_empty() {
                        any_message_wants_cache |= message.cache;
                        if !system_message.is_empty() {
                            system_message.push_str("\n\n");
                        }
                        system_message.push_str(&message.string_contents());
                    }
                    continue;
                }
                let mut text = String::new();
                let mut effort = None;
                for block in message.content {
                    match block {
                        MessageContent::Text(block) => text.push_str(&block),
                        MessageContent::ToolSet(_) => {}
                        MessageContent::ReasoningEffort {
                            model_vendor,
                            effort: value,
                        } => {
                            if replay_effort
                                && model_vendor == LanguageModelVendor::Anthropic
                                && let Ok(value) = value.parse::<crate::Effort>()
                            {
                                baseline_effort.get_or_insert(value);
                                effort = Some(value);
                            }
                        }
                        _ => anyhow::bail!(
                            "Anthropic system updates must contain only text, tool sets or effort"
                        ),
                    }
                }
                // Only the last selection at this boundary governs the reply.
                let output_config = effort.and_then(|effort| {
                    let previous = effective_effort.replace(effort).or(baseline_effort);
                    (previous != Some(effort)).then_some(crate::OutputConfig {
                        effort: Some(effort),
                    })
                });

                let mut content = Vec::new();
                if !text.chars().all(char::is_whitespace) {
                    any_message_wants_cache |= message.cache;
                    content.push(RequestContent::Text {
                        text,
                        cache_control: (cache_mode == AnthropicPromptCacheMode::Legacy
                            && message.cache)
                            .then_some(CacheControl {
                                cache_type: CacheControlType::Ephemeral,
                                ttl: None,
                            }),
                    });
                }
                if !content.is_empty() || output_config.is_some() {
                    pending_system_updates.push(Message {
                        role: crate::Role::System,
                        content,
                        output_config,
                    });
                }
            }
        }
    }
    new_messages.append(&mut pending_system_updates);
    new_messages.extend(tool_updates.remove(&end));
    // A retry can select a different effort without rewriting the capture.
    if let Some(previous) = effective_effort
        && let Some(current) = request
            .thinking_effort
            .as_deref()
            .and_then(|value| value.parse::<crate::Effort>().ok())
        && current != previous
    {
        new_messages.push(Message {
            role: crate::Role::System,
            content: Vec::new(),
            output_config: Some(crate::OutputConfig {
                effort: Some(current),
            }),
        });
    }

    // When caching is enabled, mark the static prefix (tools + system) with an
    // explicit long-TTL breakpoint, and let Anthropic's automatic top-level
    // cache_control handle the short-TTL conversation breakpoint. Anthropic
    // requires that longer TTLs appear earlier in the prefix, and the prefix
    // order is tools → system → messages, so long-TTL tools/system before a
    // short-TTL conversation breakpoint is a valid mix.
    let long_lived_cache = (cache_mode == AnthropicPromptCacheMode::Automatic
        && any_message_wants_cache)
        .then_some(CacheControl {
            cache_type: CacheControlType::Ephemeral,
            ttl: Some(CacheTtl::OneHour),
        });

    let system = if system_message.is_empty() {
        None
    } else if let Some(cache_control) = long_lived_cache {
        Some(StringOrContents::Content(vec![RequestContent::Text {
            text: system_message,
            cache_control: Some(cache_control),
        }]))
    } else {
        Some(StringOrContents::String(system_message))
    };

    let mut tools: Vec<Tool> = request
        .tools
        .into_iter()
        .map(|tool| {
            let defer_loading = deferred_tools.contains(&tool.name);
            request_tool(tool, defer_loading)
        })
        .collect::<Result<_>>()?;
    // Deferred tools sit outside the cached prefix, and Anthropic rejects
    // `cache_control` on them.
    if let Some(cache_control) = long_lived_cache
        && let Some(last_tool) = tools.iter_mut().rfind(|tool| !tool.defer_loading)
    {
        last_tool.cache_control = Some(cache_control);
    }

    let thinking = if request.thinking_allowed {
        match mode {
            AnthropicModelMode::Thinking { budget_tokens } => {
                Some(Thinking::Enabled { budget_tokens })
            }
            AnthropicModelMode::AdaptiveThinking => Some(Thinking::Adaptive {
                display: Some(AdaptiveThinkingDisplay::Summarized),
                block_binding: crate::binds_thinking_blocks_to_prefix(&model).then_some(
                    ThinkingBlockBinding {
                        prefix_mismatch_behavior: PrefixMismatchBehavior::DropBlock,
                    },
                ),
            }),
            AnthropicModelMode::Default => None,
        }
    } else {
        opt_out
    };

    let temperature = if crate::rejects_custom_temperature(&model) {
        None
    } else {
        request.temperature.or(Some(default_temperature))
    };

    Ok(crate::Request {
        model,
        messages: new_messages,
        max_tokens: max_output_tokens,
        system,
        // Opt into Anthropic's automatic prompt caching for the conversation
        // tail. Omitting `ttl` uses the default (short) TTL, which refreshes
        // for free on every cache hit — ideal for the rapidly-changing
        // conversation suffix.
        cache_control: (cache_mode == AnthropicPromptCacheMode::Automatic
            && any_message_wants_cache)
            .then_some(CacheControl {
                cache_type: CacheControlType::Ephemeral,
                ttl: None,
            }),
        thinking,
        tools,
        tool_choice: request.tool_choice.map(|choice| match choice {
            LanguageModelToolChoice::Auto => ToolChoice::Auto,
            LanguageModelToolChoice::Any => ToolChoice::Any,
            LanguageModelToolChoice::None => ToolChoice::None,
        }),
        metadata: None,
        output_config: baseline_effort
            .or_else(|| {
                if request.thinking_allowed && matches!(mode, AnthropicModelMode::AdaptiveThinking)
                {
                    request.thinking_effort.as_deref()?.parse().ok()
                } else {
                    None
                }
            })
            .map(|effort| crate::OutputConfig {
                effort: Some(effort),
            }),
        stop_sequences: Vec::new(),
        speed: request.speed.map(Into::into),
        temperature,
        top_k: None,
        top_p: None,
        context_management: request.compact_at_tokens.map(|value| ContextManagement {
            edits: vec![ContextManagementEdit::Compact {
                trigger: Some(CompactionTrigger::InputTokens { value }),
                pause_after_compaction: None,
            }],
        }),
    })
}

pub struct AnthropicEventMapper {
    tool_uses_by_index: HashMap<usize, RawToolUse>,
    compactions_by_index: HashMap<usize, RawCompaction>,
    usage: Usage,
    stop_reason: StopReason,
    provider_name: LanguageModelProviderName,
    compaction_state_owner: LanguageModelProviderId,
    sent_request: Option<crate::Request>,
}

impl AnthropicEventMapper {
    /// `compaction_state_owner` identifies the backend whose infrastructure
    /// produced this stream, so that any `encrypted_content` it emits is only
    /// ever round-tripped back to that same backend.
    pub fn new(
        provider_name: LanguageModelProviderName,
        compaction_state_owner: LanguageModelProviderId,
        sent_request: Option<crate::Request>,
    ) -> Self {
        Self {
            tool_uses_by_index: HashMap::default(),
            compactions_by_index: HashMap::default(),
            usage: Usage::default(),
            stop_reason: StopReason::EndTurn,
            provider_name,
            compaction_state_owner,
            sent_request,
        }
    }

    pub fn map_stream(
        mut self,
        events: Pin<Box<dyn Send + Stream<Item = Result<Event, AnthropicError>>>>,
    ) -> impl Stream<Item = Result<LanguageModelCompletionEvent, LanguageModelCompletionError>>
    {
        events.flat_map(move |event| {
            futures::stream::iter(match event {
                Ok(event) => self.map_event(event),
                Err(error) => vec![Err(completion_error_from_anthropic(
                    error,
                    self.provider_name.clone(),
                ))],
            })
        })
    }

    pub fn map_event(
        &mut self,
        event: Event,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        match event {
            Event::ContentBlockStart {
                index,
                content_block,
            } => match content_block {
                ResponseContent::Text { text } => {
                    vec![Ok(LanguageModelCompletionEvent::Text(text))]
                }
                ResponseContent::Thinking { thinking } => {
                    vec![Ok(LanguageModelCompletionEvent::Thinking {
                        text: thinking,
                        signature: None,
                    })]
                }
                ResponseContent::RedactedThinking { data } => {
                    vec![Ok(LanguageModelCompletionEvent::RedactedThinking { data })]
                }
                ResponseContent::ToolUse { id, name, .. } => {
                    self.tool_uses_by_index.insert(
                        index,
                        RawToolUse {
                            id,
                            name,
                            input_json: String::new(),
                        },
                    );
                    Vec::new()
                }
                ResponseContent::Compaction {
                    content,
                    encrypted_content,
                } => {
                    let mut events = vec![Ok(LanguageModelCompletionEvent::Compaction(
                        CompactionUpdate::Started,
                    ))];
                    let compaction = self.compactions_by_index.entry(index).or_default();
                    if let Some(encrypted_content) =
                        encrypted_content.filter(|encrypted| !encrypted.is_empty())
                    {
                        compaction.encrypted_content = Some(encrypted_content);
                    }
                    if let Some(content) = content
                        && !content.is_empty()
                    {
                        compaction.summary.push_str(&content);
                        events.push(Ok(LanguageModelCompletionEvent::Compaction(
                            CompactionUpdate::SummaryDelta(content),
                        )));
                    }
                    events
                }
            },
            Event::ContentBlockDelta { index, delta } => match delta {
                ContentDelta::TextDelta { text } => {
                    vec![Ok(LanguageModelCompletionEvent::Text(text))]
                }
                ContentDelta::ThinkingDelta { thinking } => {
                    vec![Ok(LanguageModelCompletionEvent::Thinking {
                        text: thinking,
                        signature: None,
                    })]
                }
                ContentDelta::SignatureDelta { signature } => {
                    vec![Ok(LanguageModelCompletionEvent::Thinking {
                        text: "".to_string(),
                        signature: Some(signature),
                    })]
                }
                ContentDelta::CompactionDelta {
                    content,
                    encrypted_content,
                } => {
                    let Some(compaction) = self.compactions_by_index.get_mut(&index) else {
                        return vec![Err(LanguageModelCompletionError::Other(anyhow::anyhow!(
                            "Anthropic streamed a compaction delta before starting its content block"
                        )))];
                    };
                    // Unlike summary text, `encrypted_content` arrives whole:
                    // a later delta carries a complete replacement value, not
                    // a chunk to append (Anthropic's own SDKs assign it, the
                    // way they do thinking signatures).
                    if let Some(encrypted_content) =
                        encrypted_content.filter(|encrypted| !encrypted.is_empty())
                    {
                        compaction.encrypted_content = Some(encrypted_content);
                    }
                    let Some(content) = content.filter(|content| !content.is_empty()) else {
                        return Vec::new();
                    };
                    compaction.summary.push_str(&content);
                    vec![Ok(LanguageModelCompletionEvent::Compaction(
                        CompactionUpdate::SummaryDelta(content),
                    ))]
                }
                ContentDelta::InputJsonDelta { partial_json } => {
                    if let Some(tool_use) = self.tool_uses_by_index.get_mut(&index) {
                        tool_use.input_json.push_str(&partial_json);

                        // Try to convert invalid (incomplete) JSON into
                        // valid JSON that serde can accept, e.g. by closing
                        // unclosed delimiters. This way, we can update the
                        // UI with whatever has been streamed back so far.
                        if let Ok(input) =
                            serde_json::Value::from_str(&fix_streamed_json(&tool_use.input_json))
                        {
                            return vec![Ok(LanguageModelCompletionEvent::ToolUse(
                                LanguageModelToolUse {
                                    id: tool_use.id.clone().into(),
                                    name: tool_use.name.clone().into(),
                                    is_input_complete: false,
                                    raw_input: tool_use.input_json.clone(),
                                    input: LanguageModelToolUseInput::Json(input),
                                    thought_signature: None,
                                },
                            ))];
                        }
                    }
                    vec![]
                }
            },
            Event::ContentBlockStop { index } => {
                if let Some(compaction) = self.compactions_by_index.remove(&index) {
                    // A compaction block that closes without content is a
                    // documented failed compaction, which the server treats
                    // as a no-op: there is nothing to persist, and the
                    // conversation continues on the uncompacted transcript.
                    if compaction.summary.is_empty() {
                        return vec![Ok(LanguageModelCompletionEvent::Compaction(
                            CompactionUpdate::Failed,
                        ))];
                    }
                    let provider_state = compaction.encrypted_content.map(|encrypted_content| {
                        provider_compaction_state_from_encrypted_content(
                            self.compaction_state_owner.clone(),
                            encrypted_content,
                        )
                    });
                    vec![Ok(LanguageModelCompletionEvent::Compaction(
                        CompactionUpdate::Finished(CompactedContext::Summary {
                            content: compaction.summary.into(),
                            provider_state,
                        }),
                    ))]
                } else if let Some(tool_use) = self.tool_uses_by_index.remove(&index) {
                    let input_json = tool_use.input_json.trim();
                    let event_result = match parse_tool_arguments(input_json) {
                        Ok(input) => Ok(LanguageModelCompletionEvent::ToolUse(
                            LanguageModelToolUse {
                                id: tool_use.id.into(),
                                name: tool_use.name.into(),
                                is_input_complete: true,
                                input: LanguageModelToolUseInput::Json(input),
                                raw_input: tool_use.input_json.clone(),
                                thought_signature: None,
                            },
                        )),
                        Err(json_parse_err) => {
                            Ok(LanguageModelCompletionEvent::ToolUseJsonParseError {
                                id: tool_use.id.into(),
                                tool_name: tool_use.name.into(),
                                raw_input: input_json.into(),
                                json_parse_error: json_parse_err.to_string(),
                            })
                        }
                    };

                    vec![event_result]
                } else {
                    Vec::new()
                }
            }
            Event::MessageStart { message } => {
                let sent_request = self.sent_request.take();
                update_usage(&mut self.usage, &message.usage);
                let mut events = vec![
                    Ok(LanguageModelCompletionEvent::UsageUpdate(convert_usage(
                        &self.usage,
                    ))),
                    Ok(LanguageModelCompletionEvent::StartMessage {
                        message_id: message.id,
                    }),
                ];
                if !message.input_transformations.is_empty() {
                    let dropped_thinking_digests = message
                        .input_transformations
                        .iter()
                        .filter(|report| {
                            report.kind == "thinking_dropped"
                                && report.reason == "prefix_binding_mismatch"
                        })
                        .filter_map(|report| {
                            let (message, content) = report
                                .path
                                .strip_prefix("messages.")?
                                .split_once(".content.")?;
                            let message = sent_request
                                .as_ref()?
                                .messages
                                .get(message.parse::<usize>().ok()?)?;
                            if message.role != crate::Role::Assistant {
                                return None;
                            }
                            match message.content.get(content.parse::<usize>().ok()?)? {
                                crate::RequestContent::Thinking { signature, .. }
                                    if !signature.is_empty() =>
                                {
                                    Some(Sha256::digest(signature.as_bytes()).into())
                                }
                                _ => None,
                            }
                        })
                        .collect();
                    events.push(Ok(LanguageModelCompletionEvent::InputTransformations(
                        language_model_core::InputTransformations {
                            reports: message.input_transformations,
                            dropped_thinking_digests,
                        },
                    )));
                }
                events
            }
            Event::MessageDelta { delta, usage } => {
                update_usage(&mut self.usage, &usage);
                if let Some(stop_reason) = delta.stop_reason.as_deref() {
                    self.stop_reason = match stop_reason {
                        "end_turn" => StopReason::EndTurn,
                        "max_tokens" => StopReason::MaxTokens,
                        "tool_use" => StopReason::ToolUse,
                        "refusal" => {
                            StopReason::Refusal(Some(language_model_core::RefusalDetails {
                                reason: "refusal".into(),
                                categories: delta
                                    .stop_details
                                    .and_then(|details| details.category)
                                    .into_iter()
                                    .collect(),
                                // Classifier timing does not identify which content triggered it.
                                stage: None,
                            }))
                        }
                        "compaction" => StopReason::EndTurn,
                        _ => {
                            log::error!("Unexpected anthropic stop_reason: {stop_reason}");
                            StopReason::EndTurn
                        }
                    };
                }
                vec![Ok(LanguageModelCompletionEvent::UsageUpdate(
                    convert_usage(&self.usage),
                ))]
            }
            Event::MessageStop => {
                // Anthropic closes every content block before ending the
                // message, so an unclosed compaction block means the stream
                // was malformed and its finalized summary never arrived.
                // Consumers would otherwise see `Started` with no terminal
                // event and treat the compaction as still in progress.
                if !self.compactions_by_index.is_empty() {
                    self.compactions_by_index.clear();
                    return vec![Err(LanguageModelCompletionError::Other(anyhow::anyhow!(
                        "Anthropic ended the stream without finishing its compaction summary"
                    )))];
                }
                vec![Ok(LanguageModelCompletionEvent::Stop(
                    self.stop_reason.clone(),
                ))]
            }
            Event::Error { error } => {
                vec![Err(completion_error_from_anthropic_api(
                    error,
                    self.provider_name.clone(),
                ))]
            }
            _ => Vec::new(),
        }
    }
}

struct RawToolUse {
    id: String,
    name: String,
    input_json: String,
}

#[derive(Default)]
struct RawCompaction {
    summary: String,
    encrypted_content: Option<Arc<str>>,
}

/// Updates usage data by preferring counts from `new`.
fn update_usage(usage: &mut Usage, new: &Usage) {
    if let Some(input_tokens) = new.input_tokens {
        usage.input_tokens = Some(input_tokens);
    }
    if let Some(output_tokens) = new.output_tokens {
        usage.output_tokens = Some(output_tokens);
    }
    if let Some(cache_creation_input_tokens) = new.cache_creation_input_tokens {
        usage.cache_creation_input_tokens = Some(cache_creation_input_tokens);
    }
    if let Some(cache_read_input_tokens) = new.cache_read_input_tokens {
        usage.cache_read_input_tokens = Some(cache_read_input_tokens);
    }
    if let Some(iterations) = &new.iterations {
        usage.iterations = Some(iterations.clone());
    }
}

fn convert_usage(usage: &Usage) -> TokenUsage {
    if let Some(iterations) = usage.iterations.as_deref() {
        return iterations
            .iter()
            .fold(TokenUsage::default(), |mut total, iteration| {
                total.input_tokens = total
                    .input_tokens
                    .saturating_add(iteration.input_tokens.unwrap_or(0));
                total.output_tokens = total
                    .output_tokens
                    .saturating_add(iteration.output_tokens.unwrap_or(0));
                total.cache_creation_input_tokens = total
                    .cache_creation_input_tokens
                    .saturating_add(iteration.cache_creation_input_tokens.unwrap_or(0));
                total.cache_read_input_tokens = total
                    .cache_read_input_tokens
                    .saturating_add(iteration.cache_read_input_tokens.unwrap_or(0));
                total
            });
    }

    TokenUsage {
        input_tokens: usage.input_tokens.unwrap_or(0),
        output_tokens: usage.output_tokens.unwrap_or(0),
        cache_creation_input_tokens: usage.cache_creation_input_tokens.unwrap_or(0),
        cache_read_input_tokens: usage.cache_read_input_tokens.unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnthropicModelMode, UsageIteration, UsageIterationType};
    use futures::executor::block_on;
    use language_model_core::{
        ANTHROPIC_PROVIDER_ID, ANTHROPIC_PROVIDER_NAME, LanguageModelCompletionEvent,
        LanguageModelImage, LanguageModelRequestMessage, LanguageModelToolLoading, MessageContent,
        TokenUsage,
    };

    #[test]
    fn test_collect_compaction_result_returns_context_and_usage() {
        let context = CompactedContext::Summary {
            content: "Summary of the conversation.".into(),
            provider_state: None,
        };
        let usage = TokenUsage {
            input_tokens: 60_000,
            output_tokens: 1_000,
            ..Default::default()
        };
        let stream = futures::stream::iter([
            Ok(LanguageModelCompletionEvent::Compaction(
                CompactionUpdate::Started,
            )),
            Ok(LanguageModelCompletionEvent::Compaction(
                CompactionUpdate::Finished(context.clone()),
            )),
            Ok(LanguageModelCompletionEvent::UsageUpdate(usage)),
            Ok(LanguageModelCompletionEvent::Stop(StopReason::EndTurn)),
        ])
        .boxed();

        let result = block_on(collect_compaction_result(stream, ANTHROPIC_PROVIDER_NAME)).unwrap();

        assert_eq!(result, (context, usage));
    }

    #[test]
    fn test_collect_compaction_result_rejects_abandoned_compaction() {
        let stream = futures::stream::iter([Ok(LanguageModelCompletionEvent::Compaction(
            CompactionUpdate::Failed,
        ))])
        .boxed();

        let error =
            block_on(collect_compaction_result(stream, ANTHROPIC_PROVIDER_NAME)).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("abandoned compaction without producing replacement context")
        );
    }

    fn message(role: Role, content: Vec<MessageContent>) -> LanguageModelRequestMessage {
        LanguageModelRequestMessage {
            role,
            content,
            cache: false,
            reasoning_details: None,
        }
    }

    fn convert_system_updates(request: LanguageModelRequest) -> Result<crate::Request> {
        into_anthropic(
            request,
            "claude-sonnet-5-5".into(),
            1.0,
            4096,
            AnthropicModelMode::AdaptiveThinking,
            None,
            true,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
    }

    #[test]
    fn inline_declarations_survive_conversion_and_disable_calls_during_compaction() -> Result<()> {
        use language_model_core::MessageContent::ToolSet;
        let tool = LanguageModelRequestTool::function(
            "read".into(),
            "Read".into(),
            serde_json::json!({"type":"object"}),
            false,
        );
        let mut request = LanguageModelRequest {
            messages: vec![
                message(Role::User, vec!["Start".into()]),
                message(Role::System, vec![ToolSet(vec![])]),
                message(Role::Assistant, vec!["Ready".into()]),
                message(Role::User, vec!["Read".into()]),
                message(Role::System, vec![ToolSet(vec![tool.clone()])]),
                message(Role::Assistant, vec!["Done".into()]),
                message(Role::User, vec!["Stop".into()]),
            ],
            ..Default::default()
        };
        let wire =
            serde_json::to_value(convert_system_updates(request.clone())?.into_compact_request())?;
        assert_eq!(
            wire["messages"][3]["content"][0]["tool"]["definition"]["name"],
            "read"
        );
        assert_eq!(
            wire["messages"][6]["content"][0],
            serde_json::json!({
                "type":"tool_removal", "tool":{"type":"tool_reference", "name":"read"}
            })
        );
        assert_eq!(wire["tool_choice"]["type"], "none");
        let mut changed = tool;
        changed.description = "Read a directory".into();
        request.tools.push(changed);
        assert!(prefix_tools(&request, "claude-sonnet-5-5").is_empty());
        assert_eq!(prefix_tools(&request, "claude-sonnet-5"), request.tools);
        let wire = serde_json::to_value(convert_system_updates(request.clone())?)?;
        assert_eq!(
            wire["messages"][6]["content"][0]["tool"]["definition"]["description"],
            "Read a directory"
        );

        // Removing the user input leaves no legal slot for a replacement.
        request.messages.pop();
        let fallback = convert_system_updates(request)?;
        assert_eq!(fallback.tools[0].description, "Read a directory");
        assert!(
            fallback
                .messages
                .iter()
                .all(|message| message.role != crate::Role::System)
        );
        Ok(())
    }

    #[test]
    fn system_updates_combine_text_with_the_latest_effort() -> Result<()> {
        let effort = |model_vendor, effort: &str| MessageContent::ReasoningEffort {
            model_vendor,
            effort: effort.into(),
        };
        let shared_request = LanguageModelRequest {
            thinking_allowed: true,
            thinking_effort: Some("medium".into()),
            messages: vec![
                message(Role::User, vec!["First".into()]),
                message(
                    Role::System,
                    vec![
                        effort(LanguageModelVendor::OpenAi, "medium"),
                        effort(LanguageModelVendor::Anthropic, "low"),
                    ],
                ),
                message(Role::Assistant, vec!["Answer".into()]),
                message(Role::User, vec!["Next".into()]),
                message(
                    Role::System,
                    vec![
                        "Opus instructions".into(),
                        effort(LanguageModelVendor::Anthropic, "low"),
                        effort(LanguageModelVendor::Anthropic, "high"),
                    ],
                ),
                message(Role::Assistant, vec!["Opus answer".into()]),
                message(Role::User, vec!["Back to Sonnet".into()]),
                message(
                    Role::System,
                    vec![
                        "Before".into(),
                        effort(LanguageModelVendor::Anthropic, "low"),
                        "After".into(),
                        effort(LanguageModelVendor::Anthropic, "medium"),
                    ],
                ),
            ],
            ..Default::default()
        };
        let request = convert_system_updates(shared_request.clone())?;
        let wire = serde_json::to_value(request)?;
        assert_eq!(wire["output_config"], serde_json::json!({"effort":"low"}));
        assert_eq!(
            wire["messages"],
            serde_json::json!([
                {"role":"user","content":[{"type":"text","text":"First"}]},
                {"role":"assistant","content":[{"type":"text","text":"Answer"}]},
                {"role":"user","content":[{"type":"text","text":"Next"}]},
                {"role":"system","content":[{"type":"text","text":"Opus instructions"}],"output_config":{"effort":"high"}},
                {"role":"assistant","content":[{"type":"text","text":"Opus answer"}]},
                {"role":"user","content":[{"type":"text","text":"Back to Sonnet"}]},
                {"role":"system","content":[{"type":"text","text":"BeforeAfter"}],"output_config":{"effort":"medium"}}
            ])
        );

        let mut retry = shared_request.clone();
        retry.thinking_effort = Some("high".into());
        let retry = convert_system_updates(retry)?;
        assert_eq!(
            retry
                .messages
                .last()
                .and_then(|message| message.output_config.as_ref())
                .and_then(|config| config.effort),
            Some(crate::Effort::High)
        );

        let mut between_tools = shared_request;
        between_tools.thinking_allowed = false;
        between_tools.thinking_effort = None;
        between_tools.messages.extend([
            message(Role::Assistant, vec!["Sonnet answer".into()]),
            message(Role::User, vec!["Use a tool".into()]),
        ]);
        let request = convert_system_updates(between_tools)?;
        assert!(matches!(request.thinking, Some(Thinking::BetweenTools)));
        let off_wire = serde_json::to_value(request)?;
        assert_eq!(off_wire["output_config"], wire["output_config"]);
        assert!(
            off_wire["messages"]
                .as_array()
                .unwrap()
                .starts_with(wire["messages"].as_array().unwrap())
        );

        Ok(())
    }

    #[test]
    fn test_caching_uses_top_level_auto_and_long_lived_prefix() {
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![
                        MessageContent::Text("Some prompt".to_string()),
                        MessageContent::Image(LanguageModelImage::empty()),
                        MessageContent::Image(LanguageModelImage::empty()),
                    ],
                    cache: true,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("Prefer terse answers.\n".into())],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![language_model_core::LanguageModelRequestTool::function(
                "do_thing".into(),
                "Does a thing.".into(),
                serde_json::json!({"type": "object"}),
                false,
            )],
            tool_choice: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: Some(1024),
        };

        let anthropic_request = into_anthropic(
            request.clone(),
            "claude-opus-4-8".to_string(),
            0.7,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&anthropic_request).unwrap()["max_tokens"],
            1024
        );
        // No message content block should carry cache_control anymore; the
        // conversation breakpoint is set via top-level automatic caching.
        assert_eq!(anthropic_request.messages.len(), 2);
        for block in anthropic_request
            .messages
            .iter()
            .flat_map(|message| &message.content)
        {
            let cache_control = match block {
                RequestContent::Text { cache_control, .. }
                | RequestContent::Thinking { cache_control, .. }
                | RequestContent::Image { cache_control, .. }
                | RequestContent::ToolUse { cache_control, .. }
                | RequestContent::ToolResult { cache_control, .. }
                | RequestContent::Compaction { cache_control, .. } => *cache_control,
                RequestContent::RedactedThinking { .. }
                | RequestContent::ToolAddition { .. }
                | RequestContent::ToolRemoval { .. } => None,
            };
            assert!(
                cache_control.is_none(),
                "message content blocks should no longer be individually marked",
            );
        }

        // Top-level cache_control opts into automatic caching with the default
        // 5-minute TTL for the conversation tail.
        assert!(matches!(
            anthropic_request.cache_control,
            Some(CacheControl {
                cache_type: CacheControlType::Ephemeral,
                ttl: None,
            })
        ));

        // System prompt is emitted in array form with a long-TTL breakpoint on
        // the final text block.
        let serialized = serde_json::to_value(&anthropic_request).unwrap();
        assert_eq!(serialized["system"][0]["text"], "You are helpful.");
        assert_eq!(
            serialized["messages"][1],
            serde_json::json!({
                "role": "system",
                "content": [{"type": "text", "text": "Prefer terse answers.\n"}]
            }),
        );
        match anthropic_request.system {
            Some(StringOrContents::Content(ref blocks)) => {
                assert_eq!(blocks.len(), 1);
                assert!(matches!(
                    blocks[0],
                    RequestContent::Text {
                        cache_control: Some(CacheControl {
                            cache_type: CacheControlType::Ephemeral,
                            ttl: Some(CacheTtl::OneHour),
                        }),
                        ..
                    }
                ));
            }
            other => panic!("expected system content array, got {other:?}"),
        }

        // The last (and only) tool carries a long-TTL breakpoint.
        assert_eq!(anthropic_request.tools.len(), 1);
        assert!(matches!(
            anthropic_request.tools[0].cache_control,
            Some(CacheControl {
                cache_type: CacheControlType::Ephemeral,
                ttl: Some(CacheTtl::OneHour),
            })
        ));

        let legacy_request = into_anthropic(
            request,
            "claude-3-5-sonnet".to_string(),
            0.7,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();
        let serialized = serde_json::to_value(&legacy_request).unwrap();
        assert_eq!(
            serialized["system"][0]["text"],
            "You are helpful.\n\nPrefer terse answers.\n"
        );
        assert_eq!(legacy_request.messages.len(), 1);
    }

    #[test]
    fn system_updates_follow_joined_users_after_dropped_thinking() -> Result<()> {
        let text = |role, text: &str| message(role, vec![text.into()]);
        let interrupted = || {
            message(
                Role::Assistant,
                vec![MessageContent::Thinking {
                    text: "Partial thinking".into(),
                    signature: None,
                }],
            )
        };
        let request = into_anthropic(
            LanguageModelRequest {
                messages: vec![
                    text(Role::User, "First"),
                    text(Role::System, "First update"),
                    interrupted(),
                    text(Role::User, "Second"),
                    text(Role::System, "Second update"),
                    text(Role::Assistant, "Reply"),
                    text(Role::User, "Third"),
                    text(Role::System, "Third update"),
                    interrupted(),
                    text(Role::User, "Follow-up"),
                ],
                ..Default::default()
            },
            "claude-opus-5-5".into(),
            1.0,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )?;
        assert_eq!(
            serde_json::to_value(request)?["messages"],
            serde_json::json!([
                {"role":"user","content":[{"type":"text","text":"First"},{"type":"text","text":"Second"}]},
                {"role":"system","content":[{"type":"text","text":"First update"}]},
                {"role":"system","content":[{"type":"text","text":"Second update"}]},
                {"role":"assistant","content":[{"type":"text","text":"Reply"}]},
                {"role":"user","content":[{"type":"text","text":"Third"},{"type":"text","text":"Follow-up"}]},
                {"role":"system","content":[{"type":"text","text":"Third update"}]}
            ])
        );
        Ok(())
    }

    #[test]
    fn test_tool_search_defers_tools_and_replays_tool_references() {
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Search the web.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::ToolUse(LanguageModelToolUse {
                        id: "toolu_01".into(),
                        name: "tool_search".into(),
                        raw_input: r#"{"query":"select:web_search"}"#.to_string(),
                        input: LanguageModelToolUseInput::Json(
                            serde_json::json!({"query": "select:web_search"}),
                        ),
                        is_input_complete: true,
                        thought_signature: None,
                    })],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::ToolResult(
                        language_model_core::LanguageModelToolResult {
                            tool_use_id: "toolu_01".into(),
                            tool_name: "tool_search".into(),
                            is_error: false,
                            content: vec![LanguageModelToolResultContent::Text(
                                "Loaded `web_search`.".into(),
                            )],
                            output: None,
                            // `removed_tool` is no longer in the request.
                            loaded_tools: vec!["web_search".into(), "removed_tool".into()],
                        },
                    )],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![
                language_model_core::LanguageModelRequestTool {
                    loading: LanguageModelToolLoading::Search,
                    ..language_model_core::LanguageModelRequestTool::function(
                        "tool_search".into(),
                        "Loads deferred tools.".into(),
                        serde_json::json!({"type": "object"}),
                        false,
                    )
                },
                language_model_core::LanguageModelRequestTool {
                    loading: LanguageModelToolLoading::Deferred,
                    ..language_model_core::LanguageModelRequestTool::function(
                        "web_search".into(),
                        "Searches the web.".into(),
                        serde_json::json!({"type": "object"}),
                        false,
                    )
                },
            ],
            tool_choice: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let convert = |request: LanguageModelRequest| {
            let anthropic_request = into_anthropic(
                request,
                "claude-opus-4-8".to_string(),
                0.7,
                4096,
                AnthropicModelMode::Default,
                None,
                false,
                AnthropicPromptCacheMode::Automatic,
                &ANTHROPIC_PROVIDER_ID,
            )
            .unwrap();
            serde_json::to_value(&anthropic_request).unwrap()
        };

        let serialized = convert(request.clone());
        assert_eq!(
            serialized["tools"],
            serde_json::json!([
                {
                    "name": "tool_search",
                    "description": "Loads deferred tools.",
                    "input_schema": {"type": "object"},
                    "cache_control": {"type": "ephemeral", "ttl": "1h"}
                },
                {
                    "name": "web_search",
                    "description": "Searches the web.",
                    "input_schema": {"type": "object"},
                    "defer_loading": true
                }
            ])
        );
        assert_eq!(
            serialized["messages"][2]["content"][0]["content"],
            serde_json::json!([{"type": "tool_reference", "tool_name": "web_search"}])
        );

        // Without a search tool nothing could load deferred tools, so they are
        // sent up front and the result's text replaces the references.
        let mut without_search = request;
        without_search.tools.remove(0);
        let serialized = convert(without_search);
        assert_eq!(serialized["tools"][0].get("defer_loading"), None);
        assert_eq!(
            serialized["messages"][2]["content"][0]["content"],
            serde_json::json!("Loaded `web_search`.")
        );
    }

    #[test]
    fn test_legacy_caching_marks_last_message_content_block() {
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![
                        MessageContent::Text("Some prompt".to_string()),
                        MessageContent::Image(LanguageModelImage::empty()),
                    ],
                    cache: true,
                    reasoning_details: None,
                },
            ],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![language_model_core::LanguageModelRequestTool::function(
                "do_thing".into(),
                "Does a thing.".into(),
                serde_json::json!({"type": "object"}),
                false,
            )],
            tool_choice: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: Some(8192),
        };

        let anthropic_request = into_anthropic(
            request,
            "claude-3-5-sonnet".to_string(),
            0.7,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Legacy,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&anthropic_request).unwrap()["max_tokens"],
            4096
        );
        assert!(anthropic_request.cache_control.is_none());
        assert!(matches!(
            anthropic_request.system,
            Some(StringOrContents::String(_))
        ));
        assert_eq!(anthropic_request.tools.len(), 1);
        assert!(anthropic_request.tools[0].cache_control.is_none());
        assert_eq!(anthropic_request.messages.len(), 1);
        assert!(matches!(
            anthropic_request.messages[0].content[0],
            RequestContent::Text {
                cache_control: None,
                ..
            }
        ));
        assert!(matches!(
            anthropic_request.messages[0].content[1],
            RequestContent::Image {
                cache_control: Some(CacheControl {
                    cache_type: CacheControlType::Ephemeral,
                    ttl: None,
                }),
                ..
            }
        ));
    }

    #[test]
    fn test_xhigh_effort_is_serialized_for_adaptive_thinking() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hi".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: true,
            thinking_effort: Some("xhigh".into()),
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let anthropic_request = into_anthropic(
            request,
            "claude-opus-4-8".to_string(),
            1.0,
            128_000,
            AnthropicModelMode::AdaptiveThinking,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            anthropic_request
                .output_config
                .and_then(|config| config.effort),
            Some(crate::Effort::XHigh)
        );
    }

    #[test]
    fn test_advertised_thinking_types() {
        for (types, thinking_allowed, expected) in [
            (
                serde_json::json!({"adaptive": {"supported": true}}),
                true,
                Some("adaptive"),
            ),
            (
                serde_json::json!({"enabled": {"supported": true}}),
                true,
                Some("enabled"),
            ),
            (serde_json::json!({}), true, None),
            (
                serde_json::json!({"disabled": {"supported": true}}),
                false,
                Some("disabled"),
            ),
            (
                serde_json::json!({
                    "disabled": {"supported": true},
                    "between_tools": {"supported": true}
                }),
                false,
                Some("disabled"),
            ),
            (
                serde_json::json!({
                    "disabled": {"supported": false},
                    "between_tools": {"supported": true}
                }),
                false,
                Some("between_tools"),
            ),
            (
                serde_json::json!({
                    "disabled": {"supported": false},
                    "between_tools": {"supported": false}
                }),
                false,
                None,
            ),
        ] {
            let types = serde_json::from_value(types).expect("valid thinking types");
            for model in ["unknown-model", "claude-opus-5-5"] {
                let request = LanguageModelRequest {
                    thinking_allowed,
                    thinking_effort: Some("max".into()),
                    ..Default::default()
                };
                let request = into_anthropic(
                    request,
                    model.to_string(),
                    1.0,
                    64_000,
                    AnthropicModelMode::Default,
                    Some(&types),
                    false,
                    AnthropicPromptCacheMode::Automatic,
                    &ANTHROPIC_PROVIDER_ID,
                )
                .expect("request should use a supported thinking mode or the model default");
                let json = serde_json::to_value(&request).expect("valid request");
                assert_eq!(json["thinking"]["type"].as_str(), expected);
                if expected.is_none() {
                    assert!(json.get("thinking").is_none());
                }
                if !thinking_allowed {
                    assert!(request.output_config.is_none());
                    assert!(json["thinking"]["block_binding"].is_null());
                }
                let count = serde_json::to_value(request.into_count_tokens_request())
                    .expect("valid token count request");
                assert_eq!(count["thinking"], json["thinking"]);
            }
        }
    }

    #[test]
    fn test_model_fallback_thinking_and_sampling_restrictions() {
        for (model, requires_adaptive, accepts_temperature) in [
            ("claude-fable-5-2", true, false),
            ("claude-mythos-5-2", true, false),
            ("claude-fable-5-1", true, false),
            ("claude-mythos-5-1", true, false),
            ("claude-fable-5", true, false),
            ("claude-mythos-5", true, false),
            ("claude-opus-5-5", true, false),
            ("claude-opus-5", true, false),
            ("claude-opus-4-8", true, false),
            ("claude-opus-4-7", true, false),
            ("claude-sonnet-5-5", true, false),
            ("claude-sonnet-5", true, false),
            ("claude-haiku-5-5", true, false),
            ("claude-mythos-preview", false, false),
            ("claude-opus-4-6", false, true),
            ("claude-haiku-5-4", false, true),
            ("claude-opus-4-10", true, false),
            ("claude-sonnet-6", true, false),
            ("claude-haiku-6", true, false),
            ("claude-fable-6", true, false),
            ("claude-mythos-6", true, false),
            ("claude-unknown-6", false, true),
            ("claude-opus-latest", false, true),
        ] {
            for thinking_allowed in [false, true] {
                let request = into_anthropic(
                    LanguageModelRequest {
                        thinking_allowed,
                        temperature: Some(0.7),
                        ..Default::default()
                    },
                    model.to_string(),
                    1.0,
                    16_000,
                    AnthropicModelMode::Thinking {
                        budget_tokens: Some(4_096),
                    },
                    None,
                    false,
                    AnthropicPromptCacheMode::Automatic,
                    &ANTHROPIC_PROVIDER_ID,
                )
                .expect("fallback request");
                assert_eq!(
                    request.temperature,
                    accepts_temperature.then_some(0.7),
                    "{model}, thinking_allowed={thinking_allowed}"
                );
                if thinking_allowed {
                    assert!(
                        matches!(
                            (requires_adaptive, request.thinking),
                            (true, Some(Thinking::Adaptive { .. }))
                                | (false, Some(Thinking::Enabled { .. }))
                        ),
                        "{model}, requires_adaptive={requires_adaptive}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_latest_models_preserve_system_updates() {
        for model in ["claude-fable-5-2", "claude-mythos-5-2"] {
            let request = into_anthropic(
                LanguageModelRequest {
                    messages: [Role::User, Role::System]
                        .into_iter()
                        .map(|role| LanguageModelRequestMessage {
                            role,
                            content: vec![MessageContent::Text("Update".into())],
                            cache: false,
                            reasoning_details: None,
                        })
                        .collect(),
                    thinking_allowed: true,
                    ..Default::default()
                },
                model.to_string(),
                1.0,
                16_000,
                AnthropicModelMode::Default,
                None,
                false,
                AnthropicPromptCacheMode::Automatic,
                &ANTHROPIC_PROVIDER_ID,
            )
            .expect("request with system update");
            assert!(request.system.is_none());
            assert_eq!(
                request
                    .messages
                    .iter()
                    .map(|message| &message.role)
                    .collect::<Vec<_>>(),
                vec![&crate::Role::User, &crate::Role::System],
                "{model}"
            );
        }
    }

    #[test]
    fn test_block_binding_sent_only_for_prefix_binding_models() {
        // Opt into dropping invalidated blocks only on models that check the prefix.
        for (model, expects_block_binding) in [
            ("claude-fable-5-2", true),
            ("claude-mythos-5-2", true),
            ("claude-opus-5-5", true),
            ("claude-fable-5-1", true),
            ("claude-fable-5", false),
            ("claude-mythos-5-1", true),
            ("claude-opus-5", false),
        ] {
            let request = LanguageModelRequest {
                thinking_allowed: true,
                ..Default::default()
            };

            let anthropic_request = into_anthropic(
                request,
                model.to_string(),
                1.0,
                128_000,
                AnthropicModelMode::AdaptiveThinking,
                None,
                false,
                AnthropicPromptCacheMode::Automatic,
                &ANTHROPIC_PROVIDER_ID,
            )
            .unwrap();

            let thinking_json =
                serde_json::to_value(anthropic_request.thinking.as_ref().unwrap()).unwrap();
            let Some(Thinking::Adaptive { block_binding, .. }) = anthropic_request.thinking else {
                panic!("{model} should send adaptive thinking");
            };
            if expects_block_binding {
                assert_eq!(
                    thinking_json,
                    serde_json::json!({
                        "type": "adaptive",
                        "display": "summarized",
                        "block_binding": {
                            "prefix_mismatch_behavior": "drop_block",
                        },
                    }),
                    "{model} should opt into dropping invalidated thinking blocks"
                );
            } else {
                assert_eq!(
                    block_binding, None,
                    "{model} must not send the block_binding beta field"
                );
            }
        }
    }

    #[test]
    fn test_thinking_disallowed_sends_explicit_opt_out_only_where_required() {
        // (model, expects_explicit_opt_out): Claude Opus 5 thinks by default
        // when the `thinking` field is omitted, so suppressing thinking
        // requires sending `{"type": "disabled"}`. Earlier Opus models treat
        // omission as "off", while Opus 5.5 and Fable reject `disabled`
        // outright, so those models must keep omitting the field.
        for (model, expects_explicit_opt_out) in [
            ("claude-opus-5", true),
            ("claude-sonnet-5", true),
            ("claude-haiku-5-5", true),
            ("claude-fable-5-2", false),
            ("claude-mythos-5-2", false),
            ("claude-opus-5-5", false),
            ("claude-opus-4-8", false),
            ("claude-fable-5", false),
        ] {
            let request = LanguageModelRequest {
                thinking_effort: Some("max".into()),
                ..Default::default()
            };

            let anthropic_request = into_anthropic(
                request,
                model.to_string(),
                1.0,
                128_000,
                AnthropicModelMode::AdaptiveThinking,
                None,
                false,
                AnthropicPromptCacheMode::Automatic,
                &ANTHROPIC_PROVIDER_ID,
            )
            .unwrap();

            if expects_explicit_opt_out {
                assert!(
                    matches!(anthropic_request.thinking, Some(Thinking::Disabled)),
                    "{model} should send an explicit thinking opt-out"
                );
                // `disabled` combined with effort `xhigh`/`max` is a 400, so
                // no effort may accompany the opt-out.
                assert!(
                    anthropic_request.output_config.is_none(),
                    "{model} must not send output_config with thinking disabled"
                );
            } else {
                assert!(
                    anthropic_request.thinking.is_none(),
                    "{model} should omit the thinking field entirely"
                );
            }
        }
    }

    #[test]
    fn test_thinking_disallowed_sends_between_tools_for_sonnet_5_5() {
        // Claude Sonnet 5.5 thinks by default but rejects `disabled`, so
        // suppressing thinking must send its lowest setting instead.
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hi".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let anthropic_request = into_anthropic(
            request,
            "claude-sonnet-5-5".to_string(),
            1.0,
            128_000,
            AnthropicModelMode::AdaptiveThinking,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        let request_json = serde_json::to_value(&anthropic_request).unwrap();
        assert_eq!(
            request_json["thinking"],
            serde_json::json!({ "type": "between_tools" })
        );
        assert!(anthropic_request.output_config.is_none());
        assert!(anthropic_request.temperature.is_none());

        let count_tokens_json =
            serde_json::to_value(anthropic_request.into_count_tokens_request()).unwrap();
        assert_eq!(
            count_tokens_json["thinking"],
            serde_json::json!({ "type": "between_tools" })
        );
    }

    #[test]
    fn test_no_cache_control_when_caching_disabled() {
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are helpful.".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hi".to_string())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![language_model_core::LanguageModelRequestTool::function(
                "do_thing".into(),
                "Does a thing.".into(),
                serde_json::json!({"type": "object"}),
                false,
            )],
            tool_choice: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let anthropic_request = into_anthropic(
            request,
            "claude-3-5-sonnet".to_string(),
            0.7,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&anthropic_request).unwrap()["max_tokens"],
            4096
        );
        assert!(anthropic_request.cache_control.is_none());
        assert!(matches!(
            anthropic_request.system,
            Some(StringOrContents::String(_))
        ));
        assert!(anthropic_request.tools[0].cache_control.is_none());
    }

    fn request_with_assistant_content(assistant_content: Vec<MessageContent>) -> crate::Request {
        let mut request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            thinking_effort: None,
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            stop: vec![],
            temperature: None,
            tools: vec![],
            tool_choice: None,
            thinking_allowed: true,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };
        request.messages.push(LanguageModelRequestMessage {
            role: Role::Assistant,
            content: assistant_content,
            cache: false,
            reasoning_details: None,
        });
        into_anthropic(
            request,
            "claude-sonnet-4-5".to_string(),
            1.0,
            16000,
            AnthropicModelMode::Thinking {
                budget_tokens: Some(10000),
            },
            None,
            false,
            AnthropicPromptCacheMode::Automatic,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap()
    }

    #[test]
    fn test_unsigned_thinking_blocks_stripped() {
        let result = request_with_assistant_content(vec![
            MessageContent::Thinking {
                text: "Cancelled mid-think, no signature".to_string(),
                signature: None,
            },
            MessageContent::Text("Some response text".to_string()),
        ]);

        let assistant_message = result
            .messages
            .iter()
            .find(|m| m.role == crate::Role::Assistant)
            .expect("assistant message should still exist");

        assert_eq!(
            assistant_message.content.len(),
            1,
            "Only the text content should remain; unsigned thinking block should be stripped"
        );
        assert!(matches!(
            &assistant_message.content[0],
            RequestContent::Text { text, .. } if text == "Some response text"
        ));
    }

    #[test]
    fn test_signed_thinking_blocks_preserved() {
        let result = request_with_assistant_content(vec![
            MessageContent::Thinking {
                text: "Completed thinking".to_string(),
                signature: Some("valid-signature".to_string()),
            },
            MessageContent::Text("Response".to_string()),
        ]);

        let assistant_message = result
            .messages
            .iter()
            .find(|m| m.role == crate::Role::Assistant)
            .expect("assistant message should exist");

        assert_eq!(
            assistant_message.content.len(),
            2,
            "Both the signed thinking block and text should be preserved"
        );
        assert!(matches!(
            &assistant_message.content[0],
            RequestContent::Thinking { thinking, signature, .. }
                if thinking == "Completed thinking" && signature == "valid-signature"
        ));
    }

    #[test]
    fn test_signed_thinking_with_omitted_text_survives_serialization() {
        let result = request_with_assistant_content(vec![MessageContent::Thinking {
            text: String::new(),
            signature: Some("valid-signature".to_string()),
        }]);

        let messages = serde_json::to_value(&result.messages).expect("serialize request messages");
        assert_eq!(
            messages.get(1),
            Some(&serde_json::json!({
                "role": "assistant",
                "content": [{
                    "type": "thinking",
                    "thinking": "",
                    "signature": "valid-signature",
                }],
            }))
        );
    }

    #[test]
    fn test_only_unsigned_thinking_block_omits_entire_message() {
        let result = request_with_assistant_content(vec![MessageContent::Thinking {
            text: "Cancelled before any text or signature".to_string(),
            signature: None,
        }]);

        let assistant_messages: Vec<_> = result
            .messages
            .iter()
            .filter(|m| m.role == crate::Role::Assistant)
            .collect();

        assert_eq!(
            assistant_messages.len(),
            0,
            "An assistant message whose only content was an unsigned thinking block \
             should be omitted entirely"
        );
    }

    #[test]
    fn test_compact_at_tokens_maps_to_context_management() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".to_string())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            ..Default::default()
        };

        let anthropic_request = into_anthropic(
            request,
            "claude-sonnet-4-5".to_string(),
            1.0,
            4096,
            AnthropicModelMode::Default,
            None,
            false,
            AnthropicPromptCacheMode::Disabled,
            &ANTHROPIC_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&anthropic_request.context_management).unwrap(),
            serde_json::json!({
                "edits": [{
                    "type": "compact_20260112",
                    "trigger": { "type": "input_tokens", "value": 100_000 }
                }]
            })
        );
    }

    #[test]
    fn test_compact_request_pauses_at_minimum_trigger() {
        let mut request =
            request_with_assistant_content(vec![MessageContent::Text("Response".to_string())]);
        request.tools.push(crate::Tool {
            name: "search".to_string(),
            description: "Search the project.".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
            eager_input_streaming: false,
            defer_loading: false,
            cache_control: None,
        });
        request.tool_choice = Some(crate::ToolChoice::Auto);
        let request = request.into_compact_request();

        assert_eq!(
            serde_json::to_value(
                request
                    .messages
                    .last()
                    .expect("compact request should contain a final message")
            )
            .expect("compact request message should serialize"),
            serde_json::json!({
                "role": "user",
                "content": [{
                    "type": "text",
                    "text": "Compact the conversation so far."
                }]
            })
        );
        assert_eq!(
            serde_json::to_value(&request.tools).expect("compact request tools should serialize"),
            serde_json::json!([{
                "name": "search",
                "description": "Search the project.",
                "input_schema": {"type": "object"}
            }])
        );
        assert_eq!(
            serde_json::to_value(&request.tool_choice)
                .expect("compact request tool choice should serialize"),
            serde_json::json!({"type": "none"})
        );
        assert_eq!(
            serde_json::to_value(&request.context_management).unwrap(),
            serde_json::json!({
                "edits": [{
                    "type": "compact_20260112",
                    "trigger": { "type": "input_tokens", "value": 50_000 },
                    "pause_after_compaction": true
                }]
            })
        );
    }

    #[test]
    fn test_no_context_management_without_compact_at_tokens() {
        let result =
            request_with_assistant_content(vec![MessageContent::Text("Response".to_string())]);

        assert!(result.context_management.is_none());
    }

    #[test]
    fn test_compaction_content_replayed_as_compaction_block() {
        let result = request_with_assistant_content(vec![
            MessageContent::Compaction(CompactedContext::Summary {
                content: "Summary of the conversation so far.".into(),
                provider_state: None,
            }),
            MessageContent::Text("Response".to_string()),
        ]);

        let assistant_message = result
            .messages
            .iter()
            .find(|m| m.role == crate::Role::Assistant)
            .expect("assistant message should exist");

        assert_eq!(
            serde_json::to_value(&assistant_message.content[0]).unwrap(),
            serde_json::json!({
                "type": "compaction",
                "content": "Summary of the conversation so far."
            })
        );
    }

    #[test]
    fn test_compaction_encrypted_content_replayed_only_for_owning_backend() {
        let summary_owned_by = |owner: LanguageModelProviderId| {
            MessageContent::Compaction(CompactedContext::Summary {
                content: "Summary of the conversation so far.".into(),
                provider_state: Some(provider_compaction_state_from_encrypted_content(
                    owner,
                    "opaque-compaction-payload",
                )),
            })
        };

        let owned = to_anthropic_content(
            summary_owned_by(ANTHROPIC_PROVIDER_ID),
            &ANTHROPIC_PROVIDER_ID,
            &HashSet::default(),
        )
        .unwrap()
        .expect("compaction block should be produced");
        assert_eq!(
            serde_json::to_value(&owned).unwrap(),
            serde_json::json!({
                "type": "compaction",
                "content": "Summary of the conversation so far.",
                "encrypted_content": "opaque-compaction-payload"
            })
        );

        // State produced by a different Anthropic-protocol backend must not
        // be round-tripped: the summary is still replayed, but without the
        // foreign encrypted payload.
        let foreign = to_anthropic_content(
            summary_owned_by(LanguageModelProviderId::new("other-anthropic-backend")),
            &ANTHROPIC_PROVIDER_ID,
            &HashSet::default(),
        )
        .unwrap()
        .expect("compaction block should be produced");
        assert_eq!(
            serde_json::to_value(&foreign).unwrap(),
            serde_json::json!({
                "type": "compaction",
                "content": "Summary of the conversation so far."
            })
        );
    }

    #[test]
    fn test_event_mapper_maps_compaction_block_and_deltas() {
        let mut mapper =
            AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);

        let start_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "compaction", "content": "Summary " }
        }))
        .unwrap();
        let delta_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "compaction_delta", "content": "in " }
        }))
        .unwrap();
        let second_delta_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "compaction_delta", "content": "chunks" }
        }))
        .unwrap();
        let stop_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_stop",
            "index": 0
        }))
        .unwrap();

        let mut events = Vec::new();
        events.extend(mapper.map_event(start_event));
        events.extend(mapper.map_event(delta_event));
        events.extend(mapper.map_event(second_delta_event));
        events.extend(mapper.map_event(stop_event));
        let events = events
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("all events should map successfully");

        assert_eq!(
            events,
            vec![
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::Started),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::SummaryDelta(
                    "Summary ".into()
                )),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::SummaryDelta(
                    "in ".into()
                )),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::SummaryDelta(
                    "chunks".into()
                )),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::Finished(
                    CompactedContext::Summary {
                        content: "Summary in chunks".into(),
                        provider_state: None,
                    }
                )),
            ]
        );
    }

    /// Mirrors the stream shape in Anthropic's SDK fixtures: the block starts
    /// with both fields null, then a single delta carries the summary text
    /// alongside the opaque `encrypted_content` that must be round-tripped.
    #[test]
    fn test_event_mapper_captures_encrypted_content_as_provider_state() {
        let mut mapper =
            AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);

        let start_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "compaction", "content": null, "encrypted_content": null }
        }))
        .unwrap();
        let delta_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": {
                "type": "compaction_delta",
                "content": "Earlier conversation summarized.",
                "encrypted_content": "opaque-compaction-payload"
            }
        }))
        .unwrap();
        let stop_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_stop",
            "index": 0
        }))
        .unwrap();

        let mut events = Vec::new();
        events.extend(mapper.map_event(start_event));
        events.extend(mapper.map_event(delta_event));
        events.extend(mapper.map_event(stop_event));
        let mut events = events
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .expect("all events should map successfully");

        let Some(LanguageModelCompletionEvent::Compaction(CompactionUpdate::Finished(
            CompactedContext::Summary {
                content,
                provider_state: Some(state),
            },
        ))) = events.pop()
        else {
            panic!("expected a finished summary carrying provider state");
        };
        assert_eq!(content.as_ref(), "Earlier conversation summarized.");
        assert_eq!(
            provider_compaction_encrypted_content(&state, &ANTHROPIC_PROVIDER_ID)
                .unwrap()
                .as_deref(),
            Some("opaque-compaction-payload")
        );
        assert_eq!(
            provider_compaction_encrypted_content(
                &state,
                &LanguageModelProviderId::new("other-anthropic-backend")
            )
            .unwrap(),
            None
        );
    }

    /// A compaction block that closes without any content is Anthropic's
    /// documented representation of a failed compaction, which the server
    /// treats as a no-op. It must surface as `Failed` -- not as an error that
    /// would kill the rest of the response.
    #[test]
    fn test_event_mapper_maps_null_content_compaction_to_failed() {
        let mut mapper =
            AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);
        let start_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "compaction", "content": null, "encrypted_content": null }
        }))
        .unwrap();
        let stop_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_stop",
            "index": 0
        }))
        .unwrap();

        assert_eq!(
            mapper
                .map_event(start_event)
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            vec![LanguageModelCompletionEvent::Compaction(
                CompactionUpdate::Started
            )]
        );
        assert_eq!(
            mapper
                .map_event(stop_event)
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            vec![LanguageModelCompletionEvent::Compaction(
                CompactionUpdate::Failed
            )]
        );
    }

    #[test]
    fn refusal_stop_carries_metadata_without_explanation_text() {
        for category in [serde_json::json!("cyber"), serde_json::Value::Null] {
            let mut mapper =
                AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);
            let event = serde_json::from_value(serde_json::json!({
                "type": "message_delta",
                "delta": {
                    "stop_reason": "refusal",
                    "stop_sequence": null,
                    "stop_details": {
                        "type": "refusal",
                        "category": category,
                        "explanation": "private user content"
                    }
                },
                "usage": {"output_tokens": 0}
            }))
            .unwrap();
            let events = mapper
                .map_event(event)
                .into_iter()
                .chain(mapper.map_event(Event::MessageStop))
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(
                matches!(&events[1], LanguageModelCompletionEvent::Stop(StopReason::Refusal(Some(details)))
                if details.categories == category.as_str().map(str::to_owned).into_iter().collect::<Vec<_>>()
                    && details.stage.is_none() && details.reason == "refusal")
            );
            assert!(
                !serde_json::to_string(&events)
                    .unwrap()
                    .contains("private user content")
            );
        }
    }

    #[test]
    fn test_event_mapper_preserves_all_input_transformations() {
        let request = request_with_assistant_content(vec![
            MessageContent::Thinking {
                text: "Interrupted thinking".into(),
                signature: None,
            },
            MessageContent::Thinking {
                text: "Signed thinking".into(),
                signature: Some("sent-signature".into()),
            },
            MessageContent::Text("Assistant response".into()),
        ]);
        let mut mapper = AnthropicEventMapper::new(
            ANTHROPIC_PROVIDER_NAME,
            ANTHROPIC_PROVIDER_ID,
            Some(request),
        );
        let start_event: Event = serde_json::from_value(serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "content": [],
                "model": "claude-fable-5-1",
                "usage": { "input_tokens": 10, "output_tokens": 0 },
                "input_transformations": [
                    {
                        "type": "thinking_dropped",
                        "path": "messages.1.content.0",
                        "reason": "prefix_binding_mismatch"
                    },
                    {
                        "type": "thinking_mismatch_allowed",
                        "path": "messages.1.content.0",
                        "reason": "prefix_binding_mismatch"
                    },
                    {
                        "type": "thinking_dropped",
                        "path": "messages.1.content.1",
                        "reason": "prefix_binding_mismatch"
                    }
                ]
            }
        }))
        .unwrap();

        let events = mapper
            .map_event(start_event)
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        let expected = language_model_core::InputTransformations {
            reports: vec![
                crate::InputTransformation {
                    kind: "thinking_dropped".into(),
                    path: "messages.1.content.0".into(),
                    reason: "prefix_binding_mismatch".into(),
                },
                crate::InputTransformation {
                    kind: "thinking_mismatch_allowed".into(),
                    path: "messages.1.content.0".into(),
                    reason: "prefix_binding_mismatch".into(),
                },
                crate::InputTransformation {
                    kind: "thinking_dropped".into(),
                    path: "messages.1.content.1".into(),
                    reason: "prefix_binding_mismatch".into(),
                },
            ],
            dropped_thinking_digests: vec![Sha256::digest(b"sent-signature").into()],
        };
        let legacy = serde_json::json!({ "InputTransformations": expected.reports });
        let legacy_expected = LanguageModelCompletionEvent::InputTransformations(
            language_model_core::InputTransformations {
                reports: expected.reports.clone(),
                dropped_thinking_digests: Vec::new(),
            },
        );
        let expected = LanguageModelCompletionEvent::InputTransformations(expected);
        assert_eq!(events.last(), Some(&expected));
        assert!(mapper.sent_request.is_none());
        let recorded = serde_json::to_value(&expected).unwrap();
        assert_eq!(
            serde_json::from_value::<LanguageModelCompletionEvent>(recorded).unwrap(),
            expected,
        );
        assert_eq!(
            serde_json::from_value::<LanguageModelCompletionEvent>(legacy).unwrap(),
            legacy_expected,
        );
    }

    #[test]
    fn test_event_mapper_rejects_compaction_delta_before_start() {
        let mut mapper =
            AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);
        let delta_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_delta",
            "index": 0,
            "delta": { "type": "compaction_delta", "content": "Summary chunk" }
        }))
        .unwrap();

        let error = mapper.map_event(delta_event).pop().unwrap().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("compaction delta before starting")
        );
    }

    #[test]
    fn test_event_mapper_rejects_stream_end_with_unfinished_compaction() {
        let mut mapper =
            AnthropicEventMapper::new(ANTHROPIC_PROVIDER_NAME, ANTHROPIC_PROVIDER_ID, None);
        let start_event: Event = serde_json::from_value(serde_json::json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "compaction", "content": "Summary " }
        }))
        .unwrap();
        let stop_event: Event = serde_json::from_value(serde_json::json!({
            "type": "message_stop"
        }))
        .unwrap();

        let started = mapper
            .map_event(start_event)
            .into_iter()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            started,
            vec![
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::Started),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::SummaryDelta(
                    "Summary ".into()
                )),
            ]
        );

        let error = mapper.map_event(stop_event).pop().unwrap().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("without finishing its compaction summary")
        );
    }

    #[test]
    fn test_usage_iterations_aggregated_from_message_delta() {
        let event: Event = serde_json::from_value(serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn", "stop_sequence": null },
            "usage": {
                "input_tokens": 100,
                "output_tokens": 39,
                "iterations": [
                    { "type": "compaction", "input_tokens": 180000, "output_tokens": 1200 },
                    { "type": "message", "input_tokens": 100, "output_tokens": 39 }
                ]
            }
        }))
        .unwrap();

        let Event::MessageDelta { usage, .. } = event else {
            panic!("expected message_delta event");
        };
        let iterations = usage.iterations.as_deref().expect("iterations expected");
        assert!(matches!(
            iterations[0],
            UsageIteration {
                iteration_type: UsageIterationType::Compaction,
                input_tokens: Some(180000),
                ..
            }
        ));
        assert!(matches!(
            iterations[1],
            UsageIteration {
                iteration_type: UsageIterationType::Message,
                input_tokens: Some(100),
                ..
            }
        ));
        assert_eq!(
            convert_usage(&usage),
            TokenUsage {
                input_tokens: 180_100,
                output_tokens: 1_239,
                ..Default::default()
            }
        );
    }
}
