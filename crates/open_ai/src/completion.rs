use anyhow::{Result, anyhow};
use collections::HashMap;
use futures::{Stream, StreamExt, stream::BoxStream};
use http_client::StatusCode;
use language_model_core::{
    CompactedContext, CompactionUpdate, LanguageModelCompletionError, LanguageModelCompletionEvent,
    LanguageModelCustomToolFormat, LanguageModelCustomToolGrammarSyntax, LanguageModelImage,
    LanguageModelProviderId, LanguageModelRequest, LanguageModelRequestMessage,
    LanguageModelRequestTool, LanguageModelRequestToolInput, LanguageModelToolChoice,
    LanguageModelToolLoading, LanguageModelToolResult, LanguageModelToolResultContent,
    LanguageModelToolUse, LanguageModelToolUseId, LanguageModelToolUseInput, MessageContent,
    ProviderErrorCategory, Role, StopReason, TokenUsage, provider_name_for_id,
    util::{fix_streamed_json, parse_tool_arguments},
};
use std::sync::Arc;

use crate::responses::{
    ContextManagement, Request as ResponseRequest, ResponseCustomToolCallItem,
    ResponseCustomToolCallOutputItem, ResponseError, ResponseFunctionCallItem,
    ResponseFunctionCallOutputContent, ResponseFunctionCallOutputItem, ResponseIncludable,
    ResponseInputContent, ResponseInputItem, ResponseMessageItem, ResponseOutputItem,
    ResponseOutputMessage, ResponseReasoningInputItem, ResponseReasoningItem,
    ResponseReasoningSummaryPart, ResponseSummary as ResponsesSummary, ResponseToolSearchCallItem,
    ResponseToolSearchOutputItem, ResponseUsage as ResponsesUsage,
    StreamEvent as ResponsesStreamEvent, ToolSearchExecution, provider_compaction_items,
    provider_compaction_state_from_items,
};
use crate::{
    FunctionContent, FunctionDefinition, ImageUrl, MessagePart, ReasoningEffort, ServiceTier,
    ToolCall, ToolCallContent,
};

const RESPONSE_MESSAGE_PHASE_COMMENTARY: &str = "commentary";
const RESPONSE_MESSAGE_PHASE_FINAL_ANSWER: &str = "final_answer";

/// Translates the request's `Speed` into the corresponding OpenAI service tier.
/// `Standard` leaves the field unset so that the project's default tier applies.
fn service_tier_for(speed: Option<language_model_core::Speed>) -> Option<ServiceTier> {
    match speed? {
        language_model_core::Speed::Fast => Some(ServiceTier::Priority),
        language_model_core::Speed::Ultrafast => Some(ServiceTier::Ultrafast),
        language_model_core::Speed::Standard => None,
    }
}

/// Omitting effort enables reasoning on Sol/Luna/Terra, which then reject temperature.
fn temperature_for_model(
    model_id: &str,
    temperature: Option<f32>,
    reasoning_effort: Option<ReasoningEffort>,
) -> Option<f32> {
    temperature.filter(|_| match model_id {
        "gpt-6-astra" | "gpt-6.1-sol" => false,
        "gpt-6-sol" | "gpt-6-luna" | "gpt-6.1-terra" => {
            reasoning_effort == Some(ReasoningEffort::None)
        }
        _ => true,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChatCompletionMaxTokensParameter {
    MaxCompletionTokens,
    MaxTokens,
}

pub fn into_open_ai(
    request: LanguageModelRequest,
    model_id: &str,
    supports_parallel_tool_calls: bool,
    supports_prompt_cache_key: bool,
    max_output_tokens: Option<u64>,
    max_tokens_parameter: ChatCompletionMaxTokensParameter,
    reasoning_effort: Option<ReasoningEffort>,
    interleaved_reasoning: bool,
) -> Result<crate::Request> {
    let max_output_tokens = request.effective_max_output_tokens(max_output_tokens);
    if request
        .tools
        .iter()
        .any(|tool| matches!(tool.input, LanguageModelRequestToolInput::Custom { .. }))
    {
        return Err(anyhow!(
            "OpenAI Chat Completions does not support custom tools; use Responses API instead"
        ));
    }

    let stream = !model_id.starts_with("o1-");
    let service_tier = service_tier_for(request.speed);

    let mut messages = Vec::new();
    let mut current_reasoning: Option<String> = None;
    for message in request.messages {
        let reasoning_details = interleaved_reasoning
            .then(|| message.reasoning_details.clone())
            .flatten();
        for content in message.content {
            match content {
                MessageContent::Thinking { text, .. } if interleaved_reasoning => {
                    current_reasoning.get_or_insert_default().push_str(&text);
                }
                MessageContent::Text(text) => {
                    let should_add = if message.role == Role::User {
                        // Including whitespace-only user messages can cause error with OpenAI compatible APIs
                        // See https://github.com/zed-industries/zed/issues/40097
                        !text.trim().is_empty()
                    } else {
                        !text.is_empty()
                    };
                    if should_add {
                        add_message_content_part(
                            MessagePart::Text { text },
                            message.role,
                            &mut messages,
                            reasoning_details.clone(),
                        );
                        if let Some(reasoning) = current_reasoning.take() {
                            if let Some(crate::RequestMessage::Assistant {
                                reasoning_content,
                                ..
                            }) = messages.last_mut()
                            {
                                // The message may already hold reasoning from before a tool call.
                                reasoning_content
                                    .get_or_insert_default()
                                    .push_str(&reasoning);
                            }
                        }
                    }
                }
                // Without interleaved reasoning there is no field to replay thinking in.
                // Replaying it as assistant text teaches the model to write its reasoning
                // into visible output.
                MessageContent::Thinking { .. }
                | MessageContent::RedactedThinking(_)
                | MessageContent::Compaction(_)
                | MessageContent::ToolSet(_)
                | MessageContent::ReasoningEffort { .. } => {}
                MessageContent::Image(image) => {
                    add_message_content_part(
                        MessagePart::Image {
                            image_url: ImageUrl {
                                url: image.to_base64_url(),
                                detail: None,
                            },
                        },
                        message.role,
                        &mut messages,
                        reasoning_details.clone(),
                    );
                }
                MessageContent::ToolUse(tool_use) => {
                    let LanguageModelToolUseInput::Json(input) = &tool_use.input else {
                        return Err(anyhow!(
                            "OpenAI Chat Completions cannot replay custom tool call `{}`",
                            tool_use.name
                        ));
                    };
                    let tool_call = ToolCall {
                        id: tool_use.id.to_string(),
                        content: ToolCallContent::Function {
                            function: FunctionContent {
                                name: tool_use.name.to_string(),
                                arguments: serde_json::to_string(input).unwrap_or_default(),
                                thought_signature: interleaved_reasoning
                                    .then(|| tool_use.thought_signature.clone())
                                    .flatten(),
                            },
                        },
                    };

                    if let Some(crate::RequestMessage::Assistant {
                        tool_calls,
                        reasoning_details: existing_reasoning_details,
                        ..
                    }) = messages.last_mut()
                        && existing_reasoning_details == &reasoning_details
                    {
                        tool_calls.push(tool_call);
                    } else {
                        messages.push(crate::RequestMessage::Assistant {
                            content: None,
                            tool_calls: vec![tool_call],
                            reasoning_content: current_reasoning.take(),
                            reasoning_details: reasoning_details.clone(),
                        });
                    }
                }
                MessageContent::ToolResult(tool_result) => {
                    let content: Vec<MessagePart> = tool_result
                        .content
                        .iter()
                        .map(|part| match part {
                            LanguageModelToolResultContent::Text(text) => MessagePart::Text {
                                text: text.to_string(),
                            },
                            LanguageModelToolResultContent::Image(image) => MessagePart::Image {
                                image_url: ImageUrl {
                                    url: image.to_base64_url(),
                                    detail: None,
                                },
                            },
                        })
                        .collect();

                    messages.push(crate::RequestMessage::Tool {
                        content: content.into(),
                        tool_call_id: tool_result.tool_use_id.to_string(),
                    });
                }
            }
        }
    }

    Ok(crate::Request {
        model: model_id.into(),
        messages,
        stream,
        stream_options: if stream {
            Some(crate::StreamOptions::default())
        } else {
            None
        },
        stop: request.stop,
        temperature: temperature_for_model(
            model_id,
            request.temperature.or(Some(1.0)),
            reasoning_effort,
        ),
        max_completion_tokens: match max_tokens_parameter {
            ChatCompletionMaxTokensParameter::MaxCompletionTokens => max_output_tokens,
            ChatCompletionMaxTokensParameter::MaxTokens => None,
        },
        max_tokens: match max_tokens_parameter {
            ChatCompletionMaxTokensParameter::MaxCompletionTokens => None,
            ChatCompletionMaxTokensParameter::MaxTokens => max_output_tokens,
        },
        parallel_tool_calls: if supports_parallel_tool_calls && !request.tools.is_empty() {
            Some(supports_parallel_tool_calls)
        } else {
            None
        },
        prompt_cache_key: if supports_prompt_cache_key {
            request.prompt_cache_key.or(request.thread_id)
        } else {
            None
        },
        tools: request
            .tools
            .into_iter()
            .map(|tool| match tool.input {
                LanguageModelRequestToolInput::Function { input_schema, .. } => {
                    Ok(crate::ToolDefinition::Function {
                        function: FunctionDefinition {
                            name: tool.name,
                            description: Some(tool.description),
                            parameters: Some(input_schema),
                        },
                    })
                }
                LanguageModelRequestToolInput::Custom { .. } => Err(anyhow!(
                    "OpenAI Chat Completions does not support custom tools; use Responses API instead"
                )),
            })
            .collect::<Result<_>>()?,
        tool_choice: request.tool_choice.map(tool_choice),
        reasoning_effort,
        service_tier,
    })
}

fn tool_choice(choice: LanguageModelToolChoice) -> crate::ToolChoice {
    match choice {
        LanguageModelToolChoice::Auto => crate::ToolChoice::Auto,
        LanguageModelToolChoice::Any => crate::ToolChoice::Required,
        LanguageModelToolChoice::None => crate::ToolChoice::None,
    }
}

#[derive(Default)]
struct AdditionalTools {
    additions: HashMap<usize, ResponseInputItem>,
    introduced_at: HashMap<String, usize>,
    choice: Option<crate::ToolChoice>,
}

fn additional_tools(request: &mut LanguageModelRequest) -> Result<AdditionalTools> {
    use crate::responses::{AllowedTool, AllowedTools, AllowedToolsMode};

    let snapshots = language_model_core::tool_snapshots(request);
    let Some(initial) = snapshots.first() else {
        return Ok(AdditionalTools::default());
    };
    // An opaque Responses window may already declare some of these names.
    if request
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| matches!(content, MessageContent::Compaction(_)))
    {
        return Ok(AdditionalTools::default());
    }

    let mut declared = initial.by_name.clone();
    let mut updates = AdditionalTools::default();
    for [previous, snapshot] in snapshots.array_windows() {
        let mut tools = Vec::new();
        for tool in snapshot.additions_since(previous) {
            if let Some(definition) = declared.insert(&tool.name, tool) {
                // Responses only permits one definition per name. Fall back
                // to the live set without emitting any of the earlier changes.
                if definition != tool {
                    return Ok(AdditionalTools::default());
                }
            } else {
                updates
                    .introduced_at
                    .insert(tool.name.clone(), snapshot.before_message);
                tools.push(response_tool_definition(tool.clone())?);
            }
        }
        if !tools.is_empty() {
            updates.additions.insert(
                snapshot.before_message,
                ResponseInputItem::AdditionalTools {
                    role: crate::Role::Developer,
                    tools,
                },
            );
        }
    }
    // The last snapshot is the live set, so any extra declarations are
    // withdrawn. Responses only accepts top-level names in allowed_tools,
    // not additional_tools, tool_search, or tools loaded by a search.
    if request.tools.is_empty() {
        updates.choice = Some(crate::ToolChoice::None);
    } else if declared.len() > request.tools.len()
        && request.tool_choice != Some(LanguageModelToolChoice::None)
    {
        let mut tools = Vec::new();
        for tool in &request.tools {
            if tool.loading != LanguageModelToolLoading::Eager
                || !initial.by_name.contains_key(tool.name.as_str())
            {
                return Ok(AdditionalTools::default());
            }
            let name = tool.name.clone();
            tools.push(match tool.input {
                LanguageModelRequestToolInput::Function { .. } => AllowedTool::Function { name },
                LanguageModelRequestToolInput::Custom { .. } => AllowedTool::Custom { name },
            });
        }
        let mode = if request.tool_choice == Some(LanguageModelToolChoice::Any) {
            AllowedToolsMode::Required
        } else {
            AllowedToolsMode::Auto
        };
        updates.choice = Some(crate::ToolChoice::Allowed(AllowedTools::AllowedTools {
            mode,
            tools,
        }));
    }
    request.tools = initial.tools.to_vec();
    Ok(updates)
}

/// `compaction_state_owner` identifies the backend this request will be sent
/// to for the purpose of replaying provider-native compaction state. Multiple
/// backends share this conversion, but their encrypted compaction items are
/// not interchangeable, so only state owned by this id is replayed; state
/// owned by any other backend falls back to replaying the full transcript.
pub fn into_open_ai_response(
    mut request: LanguageModelRequest,
    model_id: &str,
    supports_parallel_tool_calls: bool,
    supports_prompt_cache_key: bool,
    max_output_tokens: Option<u64>,
    default_reasoning_effort: Option<ReasoningEffort>,
    supports_none_reasoning_effort: bool,
    compaction_state_owner: &LanguageModelProviderId,
) -> Result<ResponseRequest> {
    let max_output_tokens = request.effective_max_output_tokens(max_output_tokens);
    let stream = !model_id.starts_with("o1-");
    anyhow::ensure!(
        !request.tools.is_empty() || request.tool_choice != Some(LanguageModelToolChoice::Any),
        "cannot require a tool from an empty set"
    );
    let mut updates = if crate::supports_additional_tools(model_id) {
        additional_tools(&mut request)?
    } else {
        AdditionalTools::default()
    };
    let deferred_tools = request.deferred_tool_names();

    let LanguageModelRequest {
        thread_id,
        prompt_cache_key,
        prompt_id: _,
        intent: _,
        messages,
        tools,
        tool_choice: choice,
        stop: _,
        temperature,
        thinking_allowed,
        thinking_effort,
        speed,
        compact_at_tokens,
        max_output_tokens: _,
    } = request;

    let service_tier = service_tier_for(speed);

    let tool_search_tool_name = tools
        .iter()
        .find(|tool| tool.loading == LanguageModelToolLoading::Search)
        .map(|tool| tool.name.clone());
    let tool_search = tool_search_tool_name
        .as_deref()
        .map(|tool_name| ResponseToolSearch {
            tool_name,
            tools: &tools,
        });

    let mut provider_items = Vec::new();
    let mut input_items = Vec::new();
    let mut replayed_reasoning_item_indexes = HashMap::default();
    let mut tool_use_kinds_by_id = HashMap::default();
    let mut system_instructions = Vec::new();
    let mut in_initial_system_prompt = true;
    let end = messages.len();
    for (index, message) in messages.into_iter().enumerate() {
        // Collect the initial prompt separately so a compaction window cannot
        // discard it. Later instructions must retain their position.
        if message.role == Role::System && in_initial_system_prompt {
            for content in message.content {
                if let MessageContent::Text(text) = content
                    && !text.trim().is_empty()
                {
                    system_instructions.push(text);
                }
            }
            continue;
        }
        if !message.contents_empty() {
            in_initial_system_prompt = false;
        }
        input_items.extend(updates.additions.remove(&index));
        append_message_to_response_items(
            message,
            index,
            compaction_state_owner,
            tool_search.as_ref(),
            &updates.introduced_at,
            &mut replayed_reasoning_item_indexes,
            &mut tool_use_kinds_by_id,
            &mut provider_items,
            &mut input_items,
        )?;
    }
    input_items.extend(updates.additions.remove(&end));

    // With client-executed search, deferred tools reach the model only
    // through `tool_search_output`, so they stay out of the cached prefix.
    // Without a search tool nothing could load them, so they go up front.
    let tools: Vec<_> = tools
        .into_iter()
        .filter(|tool| !deferred_tools.contains(&tool.name))
        .map(response_tool_definition)
        .collect::<Result<_>>()?;

    let default_reasoning_effort =
        default_reasoning_effort.filter(|effort| *effort != ReasoningEffort::None);
    let reasoning_effort = if thinking_allowed {
        thinking_effort
            .as_deref()
            .and_then(|effort| effort.parse::<ReasoningEffort>().ok())
            .filter(|effort| *effort != ReasoningEffort::None)
            .or(default_reasoning_effort)
    } else if supports_none_reasoning_effort {
        Some(ReasoningEffort::None)
    } else {
        None
    };

    let reasoning = reasoning_effort.map(|effort| crate::responses::ReasoningConfig {
        effort,
        summary: if effort == ReasoningEffort::None {
            None
        } else {
            Some(crate::responses::ReasoningSummaryMode::Auto)
        },
    });

    let include = if reasoning
        .as_ref()
        .is_some_and(|reasoning| reasoning.effort != ReasoningEffort::None)
        || input_items
            .iter()
            .any(|item| matches!(item, ResponseInputItem::Reasoning(_)))
    {
        vec![ResponseIncludable::ReasoningEncryptedContent]
    } else {
        Vec::new()
    };

    let has_tools = !tools.is_empty()
        || input_items
            .iter()
            .any(|item| matches!(item, ResponseInputItem::AdditionalTools { .. }));
    let mut input = crate::responses::ResponseInput::new(provider_items, input_items);
    if !system_instructions.is_empty() {
        // Match Codex: the current system prompt precedes even a replayed
        // compaction window, which is passed through unchanged.
        input = input.with_leading_item(ResponseInputItem::Message(ResponseMessageItem {
            role: crate::Role::Developer,
            content: vec![ResponseInputContent::Text {
                text: system_instructions.join("\n\n"),
            }],
            phase: None,
        }));
    }
    Ok(ResponseRequest {
        model: model_id.into(),
        instructions: None,
        input,
        store: Some(false),
        include,
        stream,
        temperature: temperature_for_model(model_id, temperature, reasoning_effort),
        top_p: None,
        max_output_tokens,
        parallel_tool_calls: has_tools.then_some(supports_parallel_tool_calls),
        tool_choice: updates.choice.or_else(|| choice.map(tool_choice)),
        tools,
        prompt_cache_key: if supports_prompt_cache_key {
            prompt_cache_key.or(thread_id)
        } else {
            None
        },
        reasoning,
        service_tier,
        context_management: compact_at_tokens
            .map(|compact_threshold| vec![ContextManagement::Compaction { compact_threshold }]),
    })
}

/// The request's client-executed tool search, used to replay its calls and results.
struct ResponseToolSearch<'a> {
    tool_name: &'a str,
    tools: &'a [LanguageModelRequestTool],
}

impl ResponseToolSearch<'_> {
    /// The tool named `tool_name`, if the search can load it.
    fn deferred_tool(&self, tool_name: &str) -> Option<&LanguageModelRequestTool> {
        self.tools.iter().find(|tool| {
            tool.name == tool_name && tool.loading == LanguageModelToolLoading::Deferred
        })
    }
}

/// Converts a request tool. Deferred tools need no marker: with client-executed
/// search, their definitions are only ever sent in `tool_search_output`.
fn response_tool_definition(
    tool: LanguageModelRequestTool,
) -> Result<crate::responses::ToolDefinition> {
    Ok(match (tool.input, tool.loading) {
        (
            LanguageModelRequestToolInput::Function { input_schema, .. },
            LanguageModelToolLoading::Search,
        ) => crate::responses::ToolDefinition::ToolSearch {
            execution: Some(ToolSearchExecution::Client),
            description: Some(tool.description),
            parameters: Some(input_schema),
        },
        (
            LanguageModelRequestToolInput::Function { input_schema, .. },
            LanguageModelToolLoading::Eager | LanguageModelToolLoading::Deferred,
        ) => crate::responses::ToolDefinition::Function {
            name: tool.name,
            description: Some(tool.description),
            parameters: Some(input_schema),
            strict: Some(false),
        },
        (LanguageModelRequestToolInput::Custom { .. }, LanguageModelToolLoading::Search) => {
            anyhow::bail!(
                "the tool search tool `{}` must be a function tool",
                tool.name
            )
        }
        (
            LanguageModelRequestToolInput::Custom { format },
            LanguageModelToolLoading::Eager | LanguageModelToolLoading::Deferred,
        ) => crate::responses::ToolDefinition::Custom {
            name: tool.name,
            description: if tool.description.is_empty() {
                None
            } else {
                Some(tool.description)
            },
            format: format.map(custom_tool_format_into_open_ai),
        },
    })
}

fn append_message_to_response_items(
    message: LanguageModelRequestMessage,
    index: usize,
    compaction_state_owner: &LanguageModelProviderId,
    tool_search: Option<&ResponseToolSearch>,
    introduced_at: &HashMap<String, usize>,
    replayed_reasoning_item_indexes: &mut HashMap<String, usize>,
    tool_use_kinds_by_id: &mut HashMap<LanguageModelToolUseId, ReplayToolKind>,
    provider_items: &mut Vec<serde_json::Value>,
    input_items: &mut Vec<ResponseInputItem>,
) -> Result<()> {
    let mut content_parts: Vec<ResponseInputContent> = Vec::new();

    let LanguageModelRequestMessage {
        role,
        content,
        reasoning_details,
        ..
    } = message;
    let phase = if role == Role::Assistant {
        response_message_phase_from_details(reasoning_details.as_deref())
    } else {
        None
    };

    if role == Role::Assistant {
        append_reasoning_details_to_response_items(
            reasoning_details.as_deref(),
            replayed_reasoning_item_indexes,
            input_items,
        );
    }

    for content in content {
        match content {
            MessageContent::Text(text) => {
                push_response_text_part(&role, text, &mut content_parts);
            }
            MessageContent::Thinking { .. } | MessageContent::RedactedThinking(_) => {}
            MessageContent::Compaction(CompactedContext::ProviderState(state)) => {
                // The canonical replacement window already encodes all
                // context retained at the compaction point, so everything
                // accumulated before it -- earlier input items, earlier parts
                // of this same message, and replay bookkeeping -- is
                // superseded and must not be resent. When a transcript
                // contains multiple compactions, each later window supersedes
                // the previous one, so the last compaction wins. State owned
                // by another backend yields `None`, in which case we fall
                // back to replaying the full transcript.
                if let Some(items) = provider_compaction_items(&state, compaction_state_owner)? {
                    content_parts.clear();
                    input_items.clear();
                    replayed_reasoning_item_indexes.clear();
                    tool_use_kinds_by_id.clear();
                    provider_items.clear();
                    provider_items.extend(items);
                }
            }
            MessageContent::ToolSet(_) => {}
            MessageContent::Compaction(CompactedContext::Summary { .. })
            | MessageContent::ReasoningEffort { .. } => {}
            MessageContent::Image(image) => {
                push_response_image_part(&role, image, &mut content_parts);
            }
            MessageContent::ToolUse(tool_use) => {
                flush_response_parts(
                    &role,
                    index,
                    phase.as_deref(),
                    &mut content_parts,
                    input_items,
                );
                let call_id = tool_use.id.to_string();
                if tool_search.is_some_and(|search| *search.tool_name == *tool_use.name) {
                    let LanguageModelToolUseInput::Json(arguments) = tool_use.input else {
                        anyhow::bail!("tool search arguments must be JSON");
                    };
                    tool_use_kinds_by_id.insert(tool_use.id, ReplayToolKind::ToolSearch);
                    input_items.push(ResponseInputItem::ToolSearchCall(
                        ResponseToolSearchCallItem {
                            id: None,
                            call_id: Some(call_id),
                            execution: Some(ToolSearchExecution::Client),
                            status: Some("completed".to_string()),
                            arguments,
                        },
                    ));
                    continue;
                }
                // Tools introduced by additional_tools or tool_search_output
                // live in their own namespace, not the default one.
                let name = tool_use.name.as_ref();
                let namespace = (introduced_at.get(name).is_some_and(|&at| at <= index)
                    || tool_search.is_some_and(|search| search.deferred_tool(name).is_some()))
                .then(|| name.to_owned());
                match tool_use.input {
                    LanguageModelToolUseInput::Json(_) => {
                        tool_use_kinds_by_id.insert(tool_use.id, ReplayToolKind::Function);
                        input_items.push(ResponseInputItem::FunctionCall(
                            ResponseFunctionCallItem {
                                call_id,
                                name: tool_use.name.to_string(),
                                arguments: tool_use.raw_input,
                                namespace,
                            },
                        ));
                    }
                    LanguageModelToolUseInput::Text(_) => {
                        tool_use_kinds_by_id.insert(tool_use.id, ReplayToolKind::Custom);
                        input_items.push(ResponseInputItem::CustomToolCall(
                            ResponseCustomToolCallItem {
                                id: None,
                                call_id,
                                name: tool_use.name.to_string(),
                                input: tool_use.raw_input,
                                namespace,
                            },
                        ));
                    }
                }
            }
            MessageContent::ToolResult(tool_result) => {
                flush_response_parts(
                    &role,
                    index,
                    phase.as_deref(),
                    &mut content_parts,
                    input_items,
                );
                if let Some(ReplayToolKind::ToolSearch) =
                    tool_use_kinds_by_id.get(&tool_result.tool_use_id)
                    && let Some(tool_search) = tool_search
                {
                    input_items.push(ResponseInputItem::ToolSearchOutput(
                        tool_search_output_item(&tool_result, tool_search)?,
                    ));
                    continue;
                }
                let output = match tool_result.content.as_slice() {
                    [LanguageModelToolResultContent::Text(text)] => {
                        ResponseFunctionCallOutputContent::Text(text.to_string())
                    }
                    _ => {
                        let parts = tool_result
                            .content
                            .into_iter()
                            .map(|part| match part {
                                LanguageModelToolResultContent::Text(text) => {
                                    ResponseInputContent::Text {
                                        text: text.to_string(),
                                    }
                                }
                                LanguageModelToolResultContent::Image(image) => {
                                    ResponseInputContent::Image {
                                        image_url: image.to_base64_url(),
                                    }
                                }
                            })
                            .collect();
                        ResponseFunctionCallOutputContent::List(parts)
                    }
                };
                match tool_use_kinds_by_id.get(&tool_result.tool_use_id) {
                    Some(ReplayToolKind::Custom) => {
                        input_items.push(ResponseInputItem::CustomToolCallOutput(
                            ResponseCustomToolCallOutputItem {
                                call_id: tool_result.tool_use_id.to_string(),
                                output,
                            },
                        ));
                    }
                    Some(ReplayToolKind::Function | ReplayToolKind::ToolSearch) | None => {
                        input_items.push(ResponseInputItem::FunctionCallOutput(
                            ResponseFunctionCallOutputItem {
                                call_id: tool_result.tool_use_id.to_string(),
                                output,
                            },
                        ));
                    }
                }
            }
        }
    }

    flush_response_parts(
        &role,
        index,
        phase.as_deref(),
        &mut content_parts,
        input_items,
    );
    Ok(())
}

#[derive(Clone, Copy)]
enum ReplayToolKind {
    Function,
    Custom,
    ToolSearch,
}

/// Sends the full definitions of the tools a search result loaded. The output
/// has no text field, so the result's `content` does not reach the model.
fn tool_search_output_item(
    tool_result: &LanguageModelToolResult,
    tool_search: &ResponseToolSearch,
) -> Result<ResponseToolSearchOutputItem> {
    // Tools that are gone or no longer deferred are skipped: OpenAI would
    // otherwise see a definition the request no longer offers, or a second
    // copy of a top-level tool.
    let tools = tool_result
        .loaded_tools
        .iter()
        .filter_map(|tool_name| tool_search.deferred_tool(tool_name))
        .map(|tool| response_tool_definition(tool.clone()))
        .collect::<Result<_>>()?;
    Ok(ResponseToolSearchOutputItem {
        id: None,
        call_id: Some(tool_result.tool_use_id.to_string()),
        execution: Some(ToolSearchExecution::Client),
        status: Some("completed".to_string()),
        tools,
    })
}

fn custom_tool_format_into_open_ai(
    format: LanguageModelCustomToolFormat,
) -> crate::responses::CustomToolFormat {
    match format {
        LanguageModelCustomToolFormat::Text => crate::responses::CustomToolFormat::Text,
        LanguageModelCustomToolFormat::Grammar { syntax, definition } => {
            crate::responses::CustomToolFormat::Grammar {
                syntax: match syntax {
                    LanguageModelCustomToolGrammarSyntax::Lark => {
                        crate::responses::CustomToolGrammarSyntax::Lark
                    }
                    LanguageModelCustomToolGrammarSyntax::Regex => {
                        crate::responses::CustomToolGrammarSyntax::Regex
                    }
                },
                definition,
            }
        }
    }
}

fn append_reasoning_details_to_response_items(
    reasoning_details: Option<&serde_json::Value>,
    replayed_reasoning_item_indexes: &mut HashMap<String, usize>,
    input_items: &mut Vec<ResponseInputItem>,
) {
    let Some(reasoning_details) = reasoning_details else {
        return;
    };

    let Some(metadata) = response_message_metadata_from_details(reasoning_details) else {
        return;
    };

    for reasoning_item in metadata.reasoning_items {
        push_replayed_reasoning_item(reasoning_item, replayed_reasoning_item_indexes, input_items);
    }
}

fn push_replayed_reasoning_item(
    reasoning_item: ResponseReasoningInputItem,
    replayed_reasoning_item_indexes: &mut HashMap<String, usize>,
    input_items: &mut Vec<ResponseInputItem>,
) {
    if let Some(id) = reasoning_item.id.as_ref() {
        if let Some(index) = replayed_reasoning_item_indexes.get(id) {
            input_items[*index] = ResponseInputItem::Reasoning(reasoning_item);
            return;
        }

        replayed_reasoning_item_indexes.insert(id.clone(), input_items.len());
    }

    input_items.push(ResponseInputItem::Reasoning(reasoning_item));
}

fn push_response_text_part(
    role: &Role,
    text: impl Into<String>,
    parts: &mut Vec<ResponseInputContent>,
) {
    let text = text.into();
    if text.trim().is_empty() {
        return;
    }

    match role {
        Role::Assistant => parts.push(ResponseInputContent::OutputText {
            text,
            annotations: Vec::new(),
        }),
        _ => parts.push(ResponseInputContent::Text { text }),
    }
}

fn push_response_image_part(
    role: &Role,
    image: LanguageModelImage,
    parts: &mut Vec<ResponseInputContent>,
) {
    match role {
        Role::Assistant => parts.push(ResponseInputContent::OutputText {
            text: "[image omitted]".to_string(),
            annotations: Vec::new(),
        }),
        _ => parts.push(ResponseInputContent::Image {
            image_url: image.to_base64_url(),
        }),
    }
}

fn flush_response_parts(
    role: &Role,
    _index: usize,
    phase: Option<&str>,
    parts: &mut Vec<ResponseInputContent>,
    input_items: &mut Vec<ResponseInputItem>,
) {
    if parts.is_empty() {
        return;
    }

    let item = ResponseInputItem::Message(ResponseMessageItem {
        role: match role {
            Role::User => crate::Role::User,
            Role::Assistant => crate::Role::Assistant,
            Role::System => crate::Role::Developer,
        },
        content: parts.clone(),
        phase: match role {
            Role::Assistant => phase.map(str::to_string),
            Role::User | Role::System => None,
        },
    });

    input_items.push(item);
    parts.clear();
}

fn add_message_content_part(
    new_part: MessagePart,
    role: Role,
    messages: &mut Vec<crate::RequestMessage>,
    reasoning_details: Option<Arc<serde_json::Value>>,
) {
    match (role, messages.last_mut()) {
        (Role::User, Some(crate::RequestMessage::User { content }))
        | (Role::System, Some(crate::RequestMessage::System { content, .. })) => {
            content.push_part(new_part);
        }
        (
            Role::Assistant,
            Some(crate::RequestMessage::Assistant {
                content,
                reasoning_details: existing_reasoning_details,
                ..
            }),
        ) if existing_reasoning_details == &reasoning_details => match content {
            Some(content) => content.push_part(new_part),
            // A tool call opened this message. Text after the call stays in it, so the
            // tool results still follow the message that holds their calls.
            None => *content = Some(crate::MessageContent::from(vec![new_part])),
        },
        _ => {
            messages.push(match role {
                Role::User => crate::RequestMessage::User {
                    content: crate::MessageContent::from(vec![new_part]),
                },
                Role::Assistant => crate::RequestMessage::Assistant {
                    content: Some(crate::MessageContent::from(vec![new_part])),
                    tool_calls: Vec::new(),
                    reasoning_content: None,
                    reasoning_details,
                },
                Role::System => crate::RequestMessage::System {
                    content: crate::MessageContent::from(vec![new_part]),
                },
            });
        }
    }
}

pub struct OpenAiResponseEventMapper {
    /// The backend whose infrastructure produced this stream; stamped on any
    /// compaction state it emits so replay is limited to the same backend.
    compaction_state_owner: LanguageModelProviderId,
    function_calls_by_item: HashMap<String, PendingResponseFunctionCall>,
    custom_tool_calls_by_item: HashMap<String, PendingResponseCustomToolCall>,
    reasoning_items: Vec<ResponseReasoningInputItem>,
    current_reasoning_summary_part: Option<(String, usize)>,
    current_message_phase: Option<String>,
    pending_stop_reason: Option<StopReason>,
    pending_compaction_items: usize,
    tool_search_tool_name: Option<Arc<str>>,
}

#[derive(Default)]
struct PendingResponseFunctionCall {
    call_id: String,
    name: Arc<str>,
    arguments: String,
}

struct PendingResponseCustomToolCall {
    call_id: String,
    name: Arc<str>,
    input: String,
}

impl OpenAiResponseEventMapper {
    pub fn new(compaction_state_owner: LanguageModelProviderId) -> Self {
        Self {
            compaction_state_owner,
            function_calls_by_item: HashMap::default(),
            custom_tool_calls_by_item: HashMap::default(),
            reasoning_items: Vec::new(),
            current_reasoning_summary_part: None,
            current_message_phase: None,
            pending_stop_reason: None,
            pending_compaction_items: 0,
            tool_search_tool_name: None,
        }
    }

    /// Reports client-executed `tool_search_call` items as uses of the named
    /// tool, which is the request's `ToolSearch` tool.
    pub fn with_tool_search_tool(mut self, tool_name: Arc<str>) -> Self {
        self.tool_search_tool_name = Some(tool_name);
        self
    }

    pub fn map_stream<E: Into<LanguageModelCompletionError> + 'static>(
        mut self,
        events: BoxStream<'static, Result<ResponsesStreamEvent, E>>,
    ) -> impl Stream<Item = Result<LanguageModelCompletionEvent, LanguageModelCompletionError>>
    {
        events.flat_map(move |event| {
            futures::stream::iter(match event {
                Ok(event) => self.map_event(event),
                Err(error) => vec![Err(error.into())],
            })
        })
    }

    pub fn map_event(
        &mut self,
        event: ResponsesStreamEvent,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        match event {
            ResponsesStreamEvent::OutputItemAdded { item, .. } => {
                let mut events = Vec::new();

                match &item {
                    ResponseOutputItem::Message(message) => {
                        if let Some(id) = &message.id {
                            events.push(Ok(LanguageModelCompletionEvent::StartMessage {
                                message_id: id.clone(),
                            }));
                        }
                        events.extend(self.capture_message_phase(message));
                    }
                    ResponseOutputItem::FunctionCall(function_call) => {
                        if let Some(item_id) = function_call.id.clone() {
                            let call_id = function_call
                                .call_id
                                .clone()
                                .or_else(|| function_call.id.clone())
                                .unwrap_or_else(|| item_id.clone());
                            let entry = PendingResponseFunctionCall {
                                call_id,
                                name: Arc::<str>::from(
                                    function_call.name.clone().unwrap_or_default(),
                                ),
                                arguments: function_call.arguments.clone(),
                            };
                            self.function_calls_by_item.insert(item_id, entry);
                        }
                    }
                    ResponseOutputItem::CustomToolCall(custom_tool_call) => {
                        if let Some(item_id) = custom_tool_call.id.clone() {
                            let call_id = custom_tool_call
                                .call_id
                                .clone()
                                .or_else(|| custom_tool_call.id.clone())
                                .unwrap_or_else(|| item_id.clone());
                            let entry = PendingResponseCustomToolCall {
                                call_id,
                                name: Arc::<str>::from(
                                    custom_tool_call.name.clone().unwrap_or_default(),
                                ),
                                input: custom_tool_call.input.clone(),
                            };
                            self.custom_tool_calls_by_item.insert(item_id, entry);
                        }
                    }
                    ResponseOutputItem::Compaction(_) => {
                        self.pending_compaction_items += 1;
                        events.push(Ok(LanguageModelCompletionEvent::Compaction(
                            CompactionUpdate::Started,
                        )));
                    }
                    ResponseOutputItem::Reasoning(_)
                    | ResponseOutputItem::ToolSearchCall(_)
                    | ResponseOutputItem::Unknown => {}
                }
                events
            }
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id,
                summary_index,
                delta,
                ..
            } => {
                if delta.is_empty() {
                    Vec::new()
                } else {
                    let mut events = self.begin_reasoning_summary_part(&item_id, summary_index);
                    events.push(Ok(LanguageModelCompletionEvent::Thinking {
                        text: delta,
                        signature: None,
                    }));
                    events
                }
            }
            ResponsesStreamEvent::ReasoningDelta { delta, .. }
            | ResponsesStreamEvent::ReasoningTextDelta { delta, .. } => {
                if delta.is_empty() {
                    Vec::new()
                } else {
                    vec![Ok(LanguageModelCompletionEvent::Thinking {
                        text: delta,
                        signature: None,
                    })]
                }
            }
            ResponsesStreamEvent::OutputTextDelta { delta, .. } => {
                if delta.is_empty() {
                    Vec::new()
                } else {
                    vec![Ok(LanguageModelCompletionEvent::Text(delta))]
                }
            }
            ResponsesStreamEvent::RefusalDelta { .. }
            | ResponsesStreamEvent::RefusalDone { .. } => {
                self.pending_stop_reason = Some(refusal_stop_reason("refusal"));
                Vec::new()
            }
            ResponsesStreamEvent::FunctionCallArgumentsDelta { item_id, delta, .. } => {
                if let Some(entry) = self.function_calls_by_item.get_mut(&item_id) {
                    entry.arguments.push_str(&delta);
                    if let Ok(input) = serde_json::from_str::<serde_json::Value>(
                        &fix_streamed_json(&entry.arguments),
                    ) {
                        return vec![Ok(LanguageModelCompletionEvent::ToolUse(
                            LanguageModelToolUse {
                                id: LanguageModelToolUseId::from(entry.call_id.clone()),
                                name: entry.name.clone(),
                                is_input_complete: false,
                                input: LanguageModelToolUseInput::Json(input),
                                raw_input: entry.arguments.clone(),
                                thought_signature: None,
                            },
                        ))];
                    }
                }
                Vec::new()
            }
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id, arguments, ..
            } => {
                if let Some(mut entry) = self.function_calls_by_item.remove(&item_id) {
                    if !arguments.is_empty() {
                        entry.arguments = arguments;
                    }
                    let raw_input = entry.arguments.clone();
                    self.pending_stop_reason = Some(StopReason::ToolUse);
                    match parse_tool_arguments(&entry.arguments) {
                        Ok(input) => {
                            vec![Ok(LanguageModelCompletionEvent::ToolUse(
                                LanguageModelToolUse {
                                    id: LanguageModelToolUseId::from(entry.call_id.clone()),
                                    name: entry.name.clone(),
                                    is_input_complete: true,
                                    input: LanguageModelToolUseInput::Json(input),
                                    raw_input,
                                    thought_signature: None,
                                },
                            ))]
                        }
                        Err(error) => {
                            vec![Ok(LanguageModelCompletionEvent::ToolUseJsonParseError {
                                id: LanguageModelToolUseId::from(entry.call_id.clone()),
                                tool_name: entry.name.clone(),
                                raw_input: Arc::<str>::from(raw_input),
                                json_parse_error: error.to_string(),
                            })]
                        }
                    }
                } else {
                    Vec::new()
                }
            }
            ResponsesStreamEvent::CustomToolCallInputDelta { item_id, delta, .. } => {
                if let Some(entry) = self.custom_tool_calls_by_item.get_mut(&item_id) {
                    entry.input.push_str(&delta);
                    return vec![Ok(LanguageModelCompletionEvent::ToolUse(
                        LanguageModelToolUse {
                            id: LanguageModelToolUseId::from(entry.call_id.clone()),
                            name: entry.name.clone(),
                            is_input_complete: false,
                            input: LanguageModelToolUseInput::Text(entry.input.clone()),
                            raw_input: entry.input.clone(),
                            thought_signature: None,
                        },
                    ))];
                }
                Vec::new()
            }
            ResponsesStreamEvent::CustomToolCallInputDone { item_id, input, .. } => {
                if let Some(entry) = self.custom_tool_calls_by_item.get_mut(&item_id)
                    && !input.is_empty()
                {
                    entry.input = input;
                }
                self.finish_pending_custom_tool_call(&item_id, None)
            }
            ResponsesStreamEvent::Completed { response } => {
                self.handle_completion(response, StopReason::EndTurn)
            }
            ResponsesStreamEvent::Incomplete { response } => {
                let reason = response
                    .incomplete_details
                    .as_ref()
                    .and_then(|details| details.reason.as_deref());
                let mut stop_reason = match reason {
                    Some("max_tokens" | "max_output_tokens") => StopReason::MaxTokens,
                    Some("content_filter") => {
                        let refusal = refusal_stop_reason("content_filter");
                        self.pending_stop_reason = Some(refusal.clone());
                        refusal
                    }
                    _ => self
                        .pending_stop_reason
                        .take()
                        .unwrap_or(StopReason::EndTurn),
                };

                let mut events = Vec::new();
                events.extend(self.capture_reasoning_items_from_output(&response.output));
                if response_output_contains_refusal(&response.output)
                    && !matches!(stop_reason, StopReason::MaxTokens)
                {
                    if !stop_reason.is_refusal() {
                        stop_reason = refusal_stop_reason("refusal");
                    }
                    self.pending_stop_reason = Some(stop_reason.clone());
                }
                if self.pending_stop_reason.is_none() {
                    events.extend(self.emit_tool_calls_from_output(&response.output));
                }
                if let Some(usage) = response.usage.as_ref() {
                    events.push(Ok(LanguageModelCompletionEvent::UsageUpdate(
                        token_usage_from_response_usage(usage),
                    )));
                }
                events.push(Ok(LanguageModelCompletionEvent::Stop(stop_reason)));
                events
            }
            ResponsesStreamEvent::Failed { response } => match response.error.as_ref() {
                Some(error) => vec![Err(completion_error_from_response_error(
                    error,
                    provider_name_for_id(&self.compaction_state_owner),
                ))],
                None => vec![Err(LanguageModelCompletionError::from_provider_response(
                    provider_name_for_id(&self.compaction_state_owner),
                    None,
                    Some("response.failed".to_string()),
                    response_failure_message(&response),
                    None,
                    ProviderErrorCategory::Other,
                ))],
            },
            ResponsesStreamEvent::Error { error } => {
                vec![Err(completion_error_from_response_error(
                    &error,
                    provider_name_for_id(&self.compaction_state_owner),
                ))]
            }
            ResponsesStreamEvent::GenericError { error } => {
                let error = error.into_response_error();
                vec![Err(completion_error_from_response_error(
                    &error,
                    provider_name_for_id(&self.compaction_state_owner),
                ))]
            }
            ResponsesStreamEvent::ReasoningSummaryPartAdded {
                item_id,
                summary_index,
                ..
            } => self.begin_reasoning_summary_part(&item_id, summary_index),
            ResponsesStreamEvent::OutputItemDone { item, .. } => match item {
                ResponseOutputItem::Reasoning(reasoning) => self.capture_reasoning_item(&reasoning),
                ResponseOutputItem::Message(message) => self.capture_message_phase(&message),
                ResponseOutputItem::CustomToolCall(custom_tool_call) => {
                    if let Some(item_id) = custom_tool_call.id.as_ref() {
                        self.finish_pending_custom_tool_call(item_id, Some(&custom_tool_call))
                    } else {
                        Vec::new()
                    }
                }
                ResponseOutputItem::Compaction(compaction) => {
                    self.pending_compaction_items = self.pending_compaction_items.saturating_sub(1);
                    match serde_json::to_value(ResponseInputItem::Compaction(compaction))
                        .map_err(anyhow::Error::from)
                        .and_then(|item| {
                            provider_compaction_state_from_items(
                                self.compaction_state_owner.clone(),
                                vec![item],
                            )
                        }) {
                        Ok(state) => vec![Ok(LanguageModelCompletionEvent::Compaction(
                            CompactionUpdate::Finished(CompactedContext::ProviderState(state)),
                        ))],
                        Err(error) => vec![Err(LanguageModelCompletionError::Other(error))],
                    }
                }
                ResponseOutputItem::ToolSearchCall(tool_search_call) => {
                    self.emit_tool_search_call(&tool_search_call)
                }
                ResponseOutputItem::FunctionCall(_) | ResponseOutputItem::Unknown => Vec::new(),
            },
            ResponsesStreamEvent::OutputTextDone { .. }
            | ResponsesStreamEvent::ContentPartAdded { .. }
            | ResponsesStreamEvent::ContentPartDone { .. }
            | ResponsesStreamEvent::ReasoningSummaryTextDone { .. }
            | ResponsesStreamEvent::ReasoningTextDone { .. }
            | ResponsesStreamEvent::ReasoningSummaryPartDone { .. }
            | ResponsesStreamEvent::ReasoningDone { .. }
            | ResponsesStreamEvent::Created { .. }
            | ResponsesStreamEvent::InProgress { .. }
            | ResponsesStreamEvent::Unknown => Vec::new(),
        }
    }

    fn begin_reasoning_summary_part(
        &mut self,
        item_id: &str,
        summary_index: usize,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let part = (item_id.to_string(), summary_index);
        if self.current_reasoning_summary_part.as_ref() == Some(&part) {
            return Vec::new();
        }

        let separator = self.current_reasoning_summary_part.replace(part).is_some();
        if separator {
            vec![Ok(LanguageModelCompletionEvent::Thinking {
                text: "\n\n".to_string(),
                signature: None,
            })]
        } else {
            Vec::new()
        }
    }

    fn handle_completion(
        &mut self,
        response: ResponsesSummary,
        default_reason: StopReason,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        // A compaction item that was added but never done means the server
        // already pruned its context, but we never received the canonical
        // replacement window. Continuing as if the turn succeeded would
        // leave the conversation unable to continue coherently.
        if self.pending_compaction_items > 0 {
            return vec![Err(LanguageModelCompletionError::Other(anyhow!(
                "response completed with an unfinished compaction item"
            )))];
        }

        let mut events = Vec::new();

        events.extend(self.capture_reasoning_items_from_output(&response.output));

        if response_output_contains_refusal(&response.output) {
            self.pending_stop_reason = Some(refusal_stop_reason("refusal"));
        }

        if self.pending_stop_reason.is_none() {
            events.extend(self.emit_tool_calls_from_output(&response.output));
        }

        if let Some(usage) = response.usage.as_ref() {
            events.push(Ok(LanguageModelCompletionEvent::UsageUpdate(
                token_usage_from_response_usage(usage),
            )));
        }

        let stop_reason = self.pending_stop_reason.take().unwrap_or(default_reason);
        events.push(Ok(LanguageModelCompletionEvent::Stop(stop_reason)));
        events
    }

    fn emit_tool_calls_from_output(
        &mut self,
        output: &[ResponseOutputItem],
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let mut events = Vec::new();
        for item in output {
            match item {
                ResponseOutputItem::FunctionCall(function_call) => {
                    let Some(call_id) = function_call
                        .call_id
                        .clone()
                        .or_else(|| function_call.id.clone())
                    else {
                        log::error!(
                            "Function call item missing both call_id and id: {:?}",
                            function_call
                        );
                        continue;
                    };
                    let name: Arc<str> = Arc::from(function_call.name.clone().unwrap_or_default());
                    let arguments = &function_call.arguments;
                    self.pending_stop_reason = Some(StopReason::ToolUse);
                    match parse_tool_arguments(arguments) {
                        Ok(input) => {
                            events.push(Ok(LanguageModelCompletionEvent::ToolUse(
                                LanguageModelToolUse {
                                    id: LanguageModelToolUseId::from(call_id),
                                    name,
                                    is_input_complete: true,
                                    input: LanguageModelToolUseInput::Json(input),
                                    raw_input: arguments.clone(),
                                    thought_signature: None,
                                },
                            )));
                        }
                        Err(error) => {
                            events.push(Ok(LanguageModelCompletionEvent::ToolUseJsonParseError {
                                id: LanguageModelToolUseId::from(call_id),
                                tool_name: name,
                                raw_input: Arc::<str>::from(arguments.clone()),
                                json_parse_error: error.to_string(),
                            }));
                        }
                    }
                }
                ResponseOutputItem::CustomToolCall(custom_tool_call) => {
                    events.extend(self.emit_custom_tool_call(custom_tool_call));
                }
                ResponseOutputItem::ToolSearchCall(tool_search_call) => {
                    events.extend(self.emit_tool_search_call(tool_search_call));
                }
                _ => {}
            }
        }
        events
    }

    fn emit_tool_search_call(
        &mut self,
        tool_search_call: &ResponseToolSearchCallItem,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        // OpenAI runs server-side searches itself and adds their results to the
        // response, so only client searches need a tool use.
        if tool_search_call.execution == Some(ToolSearchExecution::Server) {
            return Vec::new();
        }
        let Some(call_id) = tool_search_call.call_id.clone() else {
            return vec![Err(LanguageModelCompletionError::Other(anyhow!(
                "client tool search call is missing its call_id"
            )))];
        };
        let Some(name) = self.tool_search_tool_name.clone() else {
            return vec![Err(LanguageModelCompletionError::Other(anyhow!(
                "received a tool search call for a request without a search tool"
            )))];
        };
        self.pending_stop_reason = Some(StopReason::ToolUse);
        vec![Ok(LanguageModelCompletionEvent::ToolUse(
            LanguageModelToolUse {
                id: LanguageModelToolUseId::from(call_id),
                name,
                is_input_complete: true,
                raw_input: tool_search_call.arguments.to_string(),
                input: LanguageModelToolUseInput::Json(tool_search_call.arguments.clone()),
                thought_signature: None,
            },
        ))]
    }

    fn emit_custom_tool_call(
        &mut self,
        custom_tool_call: &crate::responses::ResponseCustomToolCall,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let Some(call_id) = custom_tool_call
            .call_id
            .clone()
            .or_else(|| custom_tool_call.id.clone())
        else {
            log::error!(
                "Custom tool call item missing both call_id and id: {:?}",
                custom_tool_call
            );
            return Vec::new();
        };
        self.pending_stop_reason = Some(StopReason::ToolUse);
        let input = custom_tool_call.input.clone();
        vec![Ok(LanguageModelCompletionEvent::ToolUse(
            LanguageModelToolUse {
                id: LanguageModelToolUseId::from(call_id),
                name: Arc::from(custom_tool_call.name.clone().unwrap_or_default()),
                is_input_complete: true,
                input: LanguageModelToolUseInput::Text(input.clone()),
                raw_input: input,
                thought_signature: None,
            },
        ))]
    }

    fn finish_pending_custom_tool_call(
        &mut self,
        item_id: &str,
        fallback: Option<&crate::responses::ResponseCustomToolCall>,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let Some(mut entry) = self.custom_tool_calls_by_item.remove(item_id) else {
            return Vec::new();
        };
        if let Some(fallback) = fallback
            && !fallback.input.is_empty()
        {
            entry.input = fallback.input.clone();
        }
        self.pending_stop_reason = Some(StopReason::ToolUse);
        vec![Ok(LanguageModelCompletionEvent::ToolUse(
            LanguageModelToolUse {
                id: LanguageModelToolUseId::from(entry.call_id),
                name: entry.name,
                is_input_complete: true,
                input: LanguageModelToolUseInput::Text(entry.input.clone()),
                raw_input: entry.input,
                thought_signature: None,
            },
        ))]
    }

    fn capture_reasoning_items_from_output(
        &mut self,
        output: &[ResponseOutputItem],
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let mut events = Vec::new();
        for item in output {
            if let ResponseOutputItem::Reasoning(reasoning) = item {
                events.extend(self.capture_reasoning_item(reasoning));
            }
        }
        events
    }

    fn capture_message_phase(
        &mut self,
        message: &ResponseOutputMessage,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        self.current_message_phase = message
            .phase
            .as_deref()
            .and_then(normalize_response_message_phase)
            .map(str::to_string);

        if self.current_message_phase.is_none() && self.reasoning_items.is_empty() {
            return Vec::new();
        }

        self.emit_response_message_metadata()
    }

    fn capture_reasoning_item(
        &mut self,
        reasoning: &ResponseReasoningItem,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let reasoning_item = response_reasoning_input_item_from_output(reasoning);

        if self.reasoning_items.contains(&reasoning_item) {
            return Vec::new();
        }

        if let Some(id) = reasoning_item.id.as_ref()
            && let Some(existing_reasoning_item) = self
                .reasoning_items
                .iter_mut()
                .find(|existing_reasoning_item| existing_reasoning_item.id.as_ref() == Some(id))
        {
            *existing_reasoning_item = reasoning_item;
        } else {
            self.reasoning_items.push(reasoning_item);
        }

        self.emit_response_message_metadata()
    }

    fn emit_response_message_metadata(
        &self,
    ) -> Vec<Result<LanguageModelCompletionEvent, LanguageModelCompletionError>> {
        let details = serde_json::to_value(ResponseMessageMetadata {
            phase: self.current_message_phase.clone(),
            reasoning_items: self.reasoning_items.clone(),
        });

        match details {
            Ok(details) => vec![Ok(LanguageModelCompletionEvent::ReasoningDetails(details))],
            Err(error) => vec![Err(LanguageModelCompletionError::Other(anyhow!(error)))],
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ResponseMessageMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reasoning_items: Vec<ResponseReasoningInputItem>,
}

fn response_message_metadata_from_details(
    details: &serde_json::Value,
) -> Option<ResponseMessageMetadata> {
    serde_json::from_value::<ResponseMessageMetadata>(details.clone()).ok()
}

fn response_message_phase_from_details(details: Option<&serde_json::Value>) -> Option<String> {
    let metadata = response_message_metadata_from_details(details?)?;
    metadata
        .phase
        .as_deref()
        .and_then(normalize_response_message_phase)
        .map(str::to_string)
}

fn normalize_response_message_phase(phase: &str) -> Option<&'static str> {
    match phase {
        RESPONSE_MESSAGE_PHASE_COMMENTARY => Some(RESPONSE_MESSAGE_PHASE_COMMENTARY),
        RESPONSE_MESSAGE_PHASE_FINAL_ANSWER => Some(RESPONSE_MESSAGE_PHASE_FINAL_ANSWER),
        _ => None,
    }
}

fn response_failure_message(response: &ResponsesSummary) -> String {
    if let Some(error) = response.error.as_ref() {
        return response_error_message(error);
    }

    response
        .status
        .as_deref()
        .map(|status| format!("response.{status}"))
        .unwrap_or_else(|| "response.failed".to_string())
}

fn completion_error_from_response_error(
    error: &ResponseError,
    provider: language_model_core::LanguageModelProviderName,
) -> LanguageModelCompletionError {
    let category = response_error_category(
        error.code.as_deref(),
        error.error_type.as_deref(),
        None,
        &error.message,
    );
    LanguageModelCompletionError::from_provider_response(
        provider,
        None,
        error.code.clone().or_else(|| error.error_type.clone()),
        error.message.clone(),
        None,
        category,
    )
}

pub(crate) fn response_error_category(
    code: Option<&str>,
    error_type: Option<&str>,
    status: Option<StatusCode>,
    message: &str,
) -> ProviderErrorCategory {
    code.and_then(response_error_category_from_discriminator)
        .or_else(|| error_type.and_then(response_error_category_from_discriminator))
        .unwrap_or_else(|| {
            status
                .map(|status| ProviderErrorCategory::from_http_status(status, message))
                .unwrap_or(ProviderErrorCategory::Other)
        })
}

fn response_error_category_from_discriminator(
    discriminator: &str,
) -> Option<ProviderErrorCategory> {
    let category = match discriminator {
        "context_length_exceeded" | "request_too_large" => {
            ProviderErrorCategory::PromptTooLarge { tokens: None }
        }
        "invalid_encrypted_content" => ProviderErrorCategory::InvalidEncryptedContent,
        "invalid_request_error" => ProviderErrorCategory::InvalidRequest,
        "authentication_error" => ProviderErrorCategory::Authentication,
        "billing_error"
        | "payment_required_error"
        | "credit_balance_exhausted"
        | "insufficient_quota"
        | "organization_spend_limit_exceeded"
        | "project_spend_limit_exceeded"
        | "organization_usage_limit_exceeded"
        | "usage_limit_reached" => ProviderErrorCategory::PaymentRequired,
        "permission_error" => ProviderErrorCategory::Permission,
        "cyber_policy" | "invalid_prompt" => ProviderErrorCategory::ContentPolicy,
        "not_found_error" => ProviderErrorCategory::EndpointNotFound,
        "conflict_error" => ProviderErrorCategory::Conflict,
        "rate_limit_error" | "rate_limit_exceeded" => ProviderErrorCategory::RateLimit,
        "timeout_error" | "request_timed_out" => ProviderErrorCategory::Timeout,
        "api_error" | "internal_server_error" | "server_error" => {
            ProviderErrorCategory::InternalServer
        }
        "overloaded_error" | "server_is_overloaded" | "slow_down" => {
            ProviderErrorCategory::Overloaded
        }
        _ => return None,
    };
    Some(category)
}

fn response_error_message(error: &ResponseError) -> String {
    let code = error.code.as_deref().filter(|code| !code.trim().is_empty());
    let message = error.message.trim();

    match (code, message.is_empty()) {
        (Some(code), false) => format!("{code}: {message}"),
        (Some(code), true) => code.to_string(),
        (None, false) => message.to_string(),
        (None, true) => "response error".to_string(),
    }
}

fn refusal_stop_reason(reason: &str) -> StopReason {
    StopReason::Refusal(Some(language_model_core::RefusalDetails {
        reason: reason.into(),
        categories: Vec::new(),
        stage: Some(language_model_core::RefusalStage::Output),
    }))
}

fn response_output_contains_refusal(output: &[ResponseOutputItem]) -> bool {
    output.iter().any(|item| {
        if let ResponseOutputItem::Message(message) = item {
            message.content.iter().any(response_content_is_refusal)
        } else {
            false
        }
    })
}

fn response_content_is_refusal(content: &serde_json::Value) -> bool {
    let content_type = content
        .get("type")
        .and_then(|content_type| content_type.as_str());
    let refusal = content
        .get("refusal")
        .and_then(|refusal| refusal.as_str())
        .unwrap_or_default();

    content_type == Some("refusal") || !refusal.is_empty()
}

pub fn token_usage_from_response_usage(usage: &ResponsesUsage) -> TokenUsage {
    let cache_read_input_tokens = usage.input_tokens_details.cached_tokens;
    let cache_creation_input_tokens = usage.input_tokens_details.cache_write_tokens;

    TokenUsage {
        input_tokens: usage
            .input_tokens
            .unwrap_or_default()
            .saturating_sub(cache_read_input_tokens)
            .saturating_sub(cache_creation_input_tokens),
        output_tokens: usage.output_tokens.unwrap_or_default(),
        cache_creation_input_tokens,
        cache_read_input_tokens,
    }
}

fn response_reasoning_input_item_from_output(
    reasoning: &ResponseReasoningItem,
) -> ResponseReasoningInputItem {
    let encrypted_content = reasoning.encrypted_content.clone();

    let summary = reasoning
        .summary
        .iter()
        .filter_map(|part| match part {
            crate::responses::ReasoningSummaryPart::SummaryText { text } => {
                Some(ResponseReasoningSummaryPart::SummaryText { text: text.clone() })
            }
            crate::responses::ReasoningSummaryPart::Unknown => None,
        })
        .collect();

    ResponseReasoningInputItem {
        id: reasoning.id.clone(),
        summary,
        content: reasoning
            .content
            .iter()
            .filter(|part| !matches!(part, crate::responses::ReasoningContentPart::Other))
            .cloned()
            .collect(),
        encrypted_content,
        status: reasoning.status.clone(),
    }
}

#[cfg(test)]
mod tests {
    use crate::responses::{
        ReasoningSummaryPart, ResponseCustomToolCall, ResponseError, ResponseFunctionToolCall,
        ResponseIncompleteDetails, ResponseInputItem, ResponseInputTokensDetails,
        ResponseOutputItem, ResponseOutputMessage, ResponseReasoningItem, ResponseSummary,
        ResponseUsage, StreamEvent as ResponsesStreamEvent, ToolDefinition,
    };
    use futures::{StreamExt, executor::block_on};
    use language_model_core::{
        LanguageModelCustomToolFormat, LanguageModelCustomToolGrammarSyntax, LanguageModelImage,
        LanguageModelRequestMessage, LanguageModelRequestTool, LanguageModelRequestToolInput,
        LanguageModelToolResult, LanguageModelToolResultContent, LanguageModelToolUse,
        LanguageModelToolUseId, LanguageModelToolUseInput, OPEN_AI_PROVIDER_ID,
        OPEN_AI_PROVIDER_NAME, ProviderErrorCategory, SharedString, Speed,
    };
    use pretty_assertions::assert_eq;
    use serde_json::json;

    use super::*;

    #[test]
    fn additional_tools_and_withdrawals_control_the_next_call() -> Result<()> {
        use language_model_core::MessageContent::{ToolSet, ToolUse};
        let tool = |name: &str| {
            LanguageModelRequestTool::function(
                name.into(),
                name.into(),
                json!({"type":"object"}),
                false,
            )
        };
        let convert = |request| -> Result<serde_json::Value> {
            Ok(serde_json::to_value(into_open_ai_response(
                request,
                "gpt-5.4",
                true,
                true,
                None,
                None,
                false,
                &OPEN_AI_PROVIDER_ID,
            )?)?)
        };
        let message = |role, block| LanguageModelRequestMessage {
            role,
            content: vec![block],
            cache: false,
            reasoning_details: None,
        };
        let mut request = LanguageModelRequest {
            tools: vec![tool("edit"), tool("read")],
            messages: vec![
                message(Role::User, "Start".into()),
                message(Role::System, ToolSet(vec![tool("edit")])),
                message(Role::Assistant, "Ready".into()),
                message(Role::User, "Review".into()),
            ],
            ..Default::default()
        };
        let initial = convert(request.clone())?;
        assert_eq!(
            initial["input"][3],
            json!({
                "type": "additional_tools", "role": "developer",
                "tools": [{"type":"function", "name":"read", "description":"read",
                           "parameters":{"type":"object"}, "strict":false}]
            })
        );
        request.messages.extend([
            message(Role::System, ToolSet(request.tools.clone())),
            message(
                Role::Assistant,
                ToolUse(LanguageModelToolUse {
                    id: "call".into(),
                    name: "read".into(),
                    raw_input: "{}".into(),
                    input: LanguageModelToolUseInput::Json(json!({})),
                    is_input_complete: true,
                    thought_signature: None,
                }),
            ),
            message(Role::User, "Continue".into()),
        ]);
        request.tools = vec![tool("edit")];
        request.tool_choice = Some(LanguageModelToolChoice::Any);
        let wire = convert(request.clone())?;
        assert_eq!(wire["input"][3], initial["input"][3]);
        assert_eq!(wire["input"][4]["namespace"], "read");
        assert_eq!(
            wire["tool_choice"],
            json!({
                "type":"allowed_tools","mode":"required","tools":[{"type":"function","name":"edit"}]
            })
        );
        request.tools.clear();
        assert!(convert(request.clone()).is_err());
        request.tool_choice = None;
        assert_eq!(convert(request.clone())?["tool_choice"], "none");

        // Neither an inline-only allowlist nor a second definition for
        // the same name is legal. Both must match a request without history.
        let mut changed = tool("read");
        changed.description = "Updated".into();
        for live in [vec![tool("read")], vec![tool("edit"), changed]] {
            request.tools = live;
            let mut flat = request.clone();
            flat.messages.retain(|message| message.role != Role::System);
            assert_eq!(convert(request.clone())?, convert(flat)?);
        }
        Ok(())
    }

    #[test]
    fn prompt_cache_key_respects_override_fallback_and_capability() -> Result<()> {
        for (explicit, thread, supported, expected) in [
            (Some("cache"), Some("thread"), true, Some("cache")),
            (Some("cache"), None, true, Some("cache")),
            (None, Some("thread"), true, Some("thread")),
            (None, None, true, None),
            (Some("cache"), Some("thread"), false, None),
            (None, Some("thread"), false, None),
        ] {
            let request = LanguageModelRequest {
                thread_id: thread.map(str::to_owned),
                prompt_cache_key: explicit.map(str::to_owned),
                ..Default::default()
            };
            let chat = into_open_ai(
                request.clone(),
                "gpt-5",
                true,
                supported,
                None,
                ChatCompletionMaxTokensParameter::MaxCompletionTokens,
                None,
                false,
            )?;
            let response = into_open_ai_response(
                request,
                "gpt-5",
                true,
                supported,
                None,
                None,
                false,
                &OPEN_AI_PROVIDER_ID,
            )?;
            assert_eq!(chat.prompt_cache_key.as_deref(), expected);
            assert_eq!(response.prompt_cache_key.as_deref(), expected);
            assert_eq!(
                response.into_compact_request().prompt_cache_key.as_deref(),
                expected
            );
        }
        Ok(())
    }

    fn map_response_events(events: Vec<ResponsesStreamEvent>) -> Vec<LanguageModelCompletionEvent> {
        block_on(async {
            OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID)
                .map_stream(Box::pin(futures::stream::iter(
                    events.into_iter().map(Ok::<_, crate::RequestError>),
                )))
                .collect::<Vec<_>>()
                .await
                .into_iter()
                .map(Result::unwrap)
                .collect()
        })
    }

    fn response_item_message(id: &str) -> ResponseOutputItem {
        ResponseOutputItem::Message(ResponseOutputMessage {
            id: Some(id.to_string()),
            role: Some("assistant".to_string()),
            status: Some("in_progress".to_string()),
            content: vec![],
            phase: None,
        })
    }

    fn response_item_function_call(id: &str, args: Option<&str>) -> ResponseOutputItem {
        ResponseOutputItem::FunctionCall(ResponseFunctionToolCall {
            id: Some(id.to_string()),
            status: Some("in_progress".to_string()),
            name: Some("get_weather".to_string()),
            call_id: Some("call_123".to_string()),
            arguments: args.map(|s| s.to_string()).unwrap_or_default(),
        })
    }

    fn response_item_custom_tool_call(id: &str, input: &str) -> ResponseOutputItem {
        ResponseOutputItem::CustomToolCall(ResponseCustomToolCall {
            id: Some(id.to_string()),
            status: Some("in_progress".to_string()),
            name: Some("apply_patch".to_string()),
            call_id: Some("call_abc".to_string()),
            input: input.to_string(),
        })
    }

    fn response_reasoning_item(
        id: &str,
        summary: Vec<ReasoningSummaryPart>,
        encrypted_content: Option<&str>,
        status: Option<String>,
    ) -> ResponseReasoningItem {
        ResponseReasoningItem {
            id: Some(id.to_string()),
            summary,
            content: Vec::new(),
            encrypted_content: encrypted_content.map(str::to_string),
            status,
        }
    }

    #[test]
    fn responses_stream_maps_text_and_usage() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_message("msg_123"),
            },
            ResponsesStreamEvent::OutputTextDelta {
                item_id: "msg_123".into(),
                output_index: 0,
                content_index: Some(0),
                delta: "Hello".into(),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary {
                    usage: Some(ResponseUsage {
                        input_tokens: Some(5),
                        input_tokens_details: ResponseInputTokensDetails {
                            cached_tokens: 2,
                            cache_write_tokens: 0,
                        },
                        output_tokens: Some(3),
                        total_tokens: Some(8),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            },
        ];

        let mapped = map_response_events(events);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::StartMessage { ref message_id } if message_id == "msg_123"
        ));
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::Text(ref text) if text == "Hello"
        ));
        assert!(matches!(
            mapped[2],
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 3,
                output_tokens: 3,
                cache_read_input_tokens: 2,
                ..
            })
        ));
        assert!(matches!(
            mapped[3],
            LanguageModelCompletionEvent::Stop(StopReason::EndTurn)
        ));
    }

    #[test]
    fn responses_stream_maps_mantle_reasoning_delta() {
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "response.reasoning.delta",
            "delta": "checking the contract terms"
        }))
        .unwrap();

        let mapped = map_response_events(vec![event]);
        assert!(matches!(
            &mapped[0],
            LanguageModelCompletionEvent::Thinking { text, signature: None }
                if text == "checking the contract terms"
        ));
    }

    #[test]
    fn response_usage_deserializes_cached_tokens() -> Result<()> {
        let usage: ResponseUsage = serde_json::from_value(json!({
            "input_tokens": 5,
            "input_tokens_details": {
                "cached_tokens": 2,
            },
            "output_tokens": 3,
            "output_tokens_details": {
                "reasoning_tokens": 1,
            },
            "total_tokens": 8,
        }))?;

        assert_eq!(usage.output_tokens_details.reasoning_tokens, 1);
        assert_eq!(
            token_usage_from_response_usage(&usage),
            TokenUsage {
                input_tokens: 3,
                output_tokens: 3,
                cache_creation_input_tokens: 0,
                cache_read_input_tokens: 2,
            }
        );

        Ok(())
    }

    #[test]
    fn response_usage_deserializes_cache_write_tokens() -> Result<()> {
        let usage: ResponseUsage = serde_json::from_value(json!({
            "input_tokens": 10,
            "input_tokens_details": {
                "cached_tokens": 2,
                "cache_write_tokens": 3,
            },
            "output_tokens": 4,
            "total_tokens": 14,
        }))?;

        assert_eq!(
            token_usage_from_response_usage(&usage),
            TokenUsage {
                input_tokens: 5,
                output_tokens: 4,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 2,
            }
        );

        Ok(())
    }

    #[test]
    fn responses_custom_tool_wire_types_round_trip() -> Result<()> {
        let tool_json = json!({
            "type": "custom",
            "name": "apply_patch",
            "description": "Apply a patch",
            "format": {
                "type": "grammar",
                "syntax": "lark",
                "definition": "start: /.+/"
            }
        });
        let tool: ToolDefinition = serde_json::from_value(tool_json.clone())?;
        assert_eq!(serde_json::to_value(tool)?, tool_json);

        let text_tool_json = json!({
            "type": "custom",
            "name": "write_text",
            "format": { "type": "text" }
        });
        let text_tool: ToolDefinition = serde_json::from_value(text_tool_json.clone())?;
        assert_eq!(serde_json::to_value(text_tool)?, text_tool_json);

        let input_json = json!({
            "type": "custom_tool_call",
            "id": "ctc_1",
            "call_id": "call_abc",
            "name": "apply_patch",
            "input": "*** Begin Patch\n*** End Patch"
        });
        let input: ResponseInputItem = serde_json::from_value(input_json.clone())?;
        assert_eq!(serde_json::to_value(input)?, input_json);

        let output_json = json!({
            "type": "custom_tool_call_output",
            "call_id": "call_abc",
            "output": "ok"
        });
        let output: ResponseInputItem = serde_json::from_value(output_json.clone())?;
        assert_eq!(serde_json::to_value(output)?, output_json);

        let output_item_json = json!({
            "id": "ctc_1",
            "type": "custom_tool_call",
            "status": "completed",
            "call_id": "call_abc",
            "name": "apply_patch",
            "input": "*** Begin Patch\n*** End Patch"
        });
        let output_item: ResponseOutputItem = serde_json::from_value(output_item_json.clone())?;
        assert_eq!(serde_json::to_value(output_item)?, output_item_json);

        let delta_json = json!({
            "type": "response.custom_tool_call_input.delta",
            "output_index": 0,
            "item_id": "ctc_1",
            "sequence_number": 5,
            "delta": "chunk"
        });
        let delta: ResponsesStreamEvent = serde_json::from_value(delta_json)?;
        assert!(matches!(
            delta,
            ResponsesStreamEvent::CustomToolCallInputDelta {
                output_index: 0,
                sequence_number: Some(5),
                ref item_id,
                ref delta,
            } if item_id == "ctc_1" && delta == "chunk"
        ));

        let done_json = json!({
            "type": "response.custom_tool_call_input.done",
            "output_index": 0,
            "item_id": "ctc_1",
            "sequence_number": 6,
            "input": "full text"
        });
        let done: ResponsesStreamEvent = serde_json::from_value(done_json)?;
        assert!(matches!(
            done,
            ResponsesStreamEvent::CustomToolCallInputDone {
                output_index: 0,
                sequence_number: Some(6),
                ref item_id,
                ref input,
            } if item_id == "ctc_1" && input == "full text"
        ));

        Ok(())
    }

    #[test]
    fn into_open_ai_response_builds_complete_payload() {
        let tool_call_id = LanguageModelToolUseId::from("call-42");
        let tool_input = json!({ "city": "Boston" });
        let tool_arguments = serde_json::to_string(&tool_input).unwrap();
        let tool_use = LanguageModelToolUse {
            id: tool_call_id.clone(),
            name: Arc::from("get_weather"),
            raw_input: tool_arguments.clone(),
            input: LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: None,
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_call_id,
            tool_name: Arc::from("get_weather"),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from("Sunny"))],
            output: Some(json!({ "forecast": "Sunny" })),
            loaded_tools: Vec::new(),
        };
        let user_image = LanguageModelImage {
            source: SharedString::from("aGVsbG8="),
        };
        let expected_image_url = user_image.to_base64_url();

        let request = LanguageModelRequest {
            thread_id: Some("thread-123".into()),
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("System context".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![
                        MessageContent::Text("Please check the weather.".into()),
                        MessageContent::Image(user_image),
                    ],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Text("Looking that up.".into()),
                        MessageContent::ToolUse(tool_use),
                    ],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::ToolResult(tool_result)],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            tools: vec![LanguageModelRequestTool::function(
                "get_weather".into(),
                "Fetches the weather".into(),
                json!({ "type": "object" }),
                false,
            )],
            tool_choice: Some(LanguageModelToolChoice::Any),
            stop: vec!["<STOP>".into()],
            temperature: None,
            thinking_allowed: true,
            thinking_effort: Some("high".into()),
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "custom-model",
            true,
            true,
            Some(2048),
            Some(ReasoningEffort::Low),
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        let expected = json!({
            "model": "custom-model",
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": "System context" }]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "Please check the weather." },
                        { "type": "input_image", "image_url": expected_image_url }
                    ]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "Looking that up.", "annotations": [] }
                    ]
                },
                {
                    "type": "function_call",
                    "call_id": "call-42",
                    "name": "get_weather",
                    "arguments": tool_arguments
                },
                {
                    "type": "function_call_output",
                    "call_id": "call-42",
                    "output": "Sunny"
                }
            ],
            "store": false,
            "include": ["reasoning.encrypted_content"],
            "stream": true,
            "max_output_tokens": 2048,
            "parallel_tool_calls": true,
            "tool_choice": "required",
            "tools": [
                {
                    "type": "function",
                    "name": "get_weather",
                    "description": "Fetches the weather",
                    "parameters": { "type": "object" },
                    "strict": false
                }
            ],
            "prompt_cache_key": "thread-123",
            "reasoning": { "effort": "high", "summary": "auto" }
        });

        assert_eq!(serialized, expected);
    }

    #[test]
    fn responses_stream_maps_custom_tool_input() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_custom_tool_call("ctc_1", ""),
            },
            ResponsesStreamEvent::CustomToolCallInputDelta {
                item_id: "ctc_1".into(),
                output_index: 0,
                delta: "*** Begin".into(),
                sequence_number: Some(1),
            },
            ResponsesStreamEvent::CustomToolCallInputDelta {
                item_id: "ctc_1".into(),
                output_index: 0,
                delta: " Patch".into(),
                sequence_number: Some(2),
            },
            ResponsesStreamEvent::CustomToolCallInputDone {
                item_id: "ctc_1".into(),
                output_index: 0,
                input: "*** Begin Patch".into(),
                sequence_number: Some(3),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: response_item_custom_tool_call("ctc_1", "*** Begin Patch"),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(
            mapped,
            vec![
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: LanguageModelToolUseId::from("call_abc"),
                    name: Arc::from("apply_patch"),
                    raw_input: "*** Begin".into(),
                    input: LanguageModelToolUseInput::Text("*** Begin".into()),
                    is_input_complete: false,
                    thought_signature: None,
                }),
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: LanguageModelToolUseId::from("call_abc"),
                    name: Arc::from("apply_patch"),
                    raw_input: "*** Begin Patch".into(),
                    input: LanguageModelToolUseInput::Text("*** Begin Patch".into()),
                    is_input_complete: false,
                    thought_signature: None,
                }),
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: LanguageModelToolUseId::from("call_abc"),
                    name: Arc::from("apply_patch"),
                    raw_input: "*** Begin Patch".into(),
                    input: LanguageModelToolUseInput::Text("*** Begin Patch".into()),
                    is_input_complete: true,
                    thought_signature: None,
                }),
                LanguageModelCompletionEvent::Stop(StopReason::ToolUse),
            ]
        );
    }

    #[test]
    fn into_open_ai_response_sends_client_tool_search_and_replays_loaded_tools() {
        let tool_call_id = LanguageModelToolUseId::from("call_search");
        let tool_use = LanguageModelToolUse {
            id: tool_call_id.clone(),
            name: Arc::from("tool_search"),
            raw_input: r#"{"query":"select:web_search"}"#.to_string(),
            input: LanguageModelToolUseInput::Json(json!({"query": "select:web_search"})),
            is_input_complete: true,
            thought_signature: None,
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_call_id,
            tool_name: Arc::from("tool_search"),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from(
                "Loaded web_search.",
            ))],
            output: None,
            // `removed_tool` is no longer in the request, so it is skipped.
            loaded_tools: vec![Arc::from("web_search"), Arc::from("removed_tool")],
        };
        let loaded_tool_use = LanguageModelToolUse {
            id: LanguageModelToolUseId::from("call_web"),
            name: Arc::from("web_search"),
            raw_input: r#"{"query":"zed"}"#.to_string(),
            input: LanguageModelToolUseInput::Json(json!({"query": "zed"})),
            is_input_complete: true,
            thought_signature: None,
        };

        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    MessageContent::ToolUse(tool_use),
                    MessageContent::ToolResult(tool_result),
                    MessageContent::ToolUse(loaded_tool_use),
                ],
                cache: false,
                reasoning_details: None,
            }],
            tools: vec![
                LanguageModelRequestTool {
                    loading: LanguageModelToolLoading::Search,
                    ..LanguageModelRequestTool::function(
                        "tool_search".into(),
                        "Load deferred tools.".into(),
                        json!({"type": "object"}),
                        false,
                    )
                },
                LanguageModelRequestTool::function(
                    "read_file".into(),
                    "Read a file.".into(),
                    json!({"type": "object"}),
                    false,
                ),
                LanguageModelRequestTool {
                    loading: LanguageModelToolLoading::Deferred,
                    ..LanguageModelRequestTool::function(
                        "web_search".into(),
                        "Search the web.".into(),
                        json!({"type": "object"}),
                        false,
                    )
                },
            ],
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.4",
            false,
            false,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();
        let serialized = serde_json::to_value(response).unwrap();
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "tool_search_call",
                    "call_id": "call_search",
                    "execution": "client",
                    "status": "completed",
                    "arguments": {"query": "select:web_search"}
                },
                {
                    "type": "tool_search_output",
                    "call_id": "call_search",
                    "execution": "client",
                    "status": "completed",
                    "tools": [{
                        "type": "function",
                        "name": "web_search",
                        "description": "Search the web.",
                        "parameters": {"type": "object"},
                        "strict": false
                    }]
                },
                {
                    "type": "function_call",
                    "call_id": "call_web",
                    "name": "web_search",
                    "arguments": "{\"query\":\"zed\"}",
                    "namespace": "web_search"
                }
            ])
        );
        assert_eq!(
            serialized["tools"],
            json!([
                {
                    "type": "tool_search",
                    "execution": "client",
                    "description": "Load deferred tools.",
                    "parameters": {"type": "object"}
                },
                {
                    "type": "function",
                    "name": "read_file",
                    "description": "Read a file.",
                    "parameters": {"type": "object"},
                    "strict": false
                }
            ])
        );
    }

    #[test]
    fn responses_stream_maps_client_tool_search_call_to_search_tool_use() {
        let tool_search_call = ResponseOutputItem::ToolSearchCall(ResponseToolSearchCallItem {
            id: Some("tsc_1".into()),
            call_id: Some("call_search".into()),
            execution: Some(ToolSearchExecution::Client),
            status: Some("completed".into()),
            arguments: json!({"query": "web"}),
        });
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: tool_search_call.clone(),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: tool_search_call.clone(),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary {
                    output: vec![tool_search_call],
                    ..ResponseSummary::default()
                },
            },
        ];

        let mapped = block_on(
            OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID)
                .with_tool_search_tool(Arc::from("tool_search"))
                .map_stream(Box::pin(futures::stream::iter(
                    events.into_iter().map(Ok::<_, crate::RequestError>),
                )))
                .collect::<Vec<_>>(),
        )
        .into_iter()
        .map(Result::unwrap)
        .collect::<Vec<_>>();

        assert_eq!(
            mapped,
            vec![
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    id: LanguageModelToolUseId::from("call_search"),
                    name: Arc::from("tool_search"),
                    raw_input: r#"{"query":"web"}"#.to_string(),
                    input: LanguageModelToolUseInput::Json(json!({"query": "web"})),
                    is_input_complete: true,
                    thought_signature: None,
                }),
                LanguageModelCompletionEvent::Stop(StopReason::ToolUse),
            ]
        );
    }

    #[test]
    fn into_open_ai_response_replays_custom_tool_calls() {
        let tool_call_id = LanguageModelToolUseId::from("call_abc");
        let raw_input = "*** Begin Patch\n*** End Patch".to_string();
        let tool_use = LanguageModelToolUse {
            id: tool_call_id.clone(),
            name: Arc::from("apply_patch"),
            raw_input: raw_input.clone(),
            input: LanguageModelToolUseInput::Text(raw_input.clone()),
            is_input_complete: true,
            thought_signature: None,
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_call_id,
            tool_name: Arc::from("apply_patch"),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from("ok"))],
            output: None,
            loaded_tools: Vec::new(),
        };

        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    MessageContent::ToolUse(tool_use),
                    MessageContent::ToolResult(tool_result),
                ],
                cache: false,
                reasoning_details: None,
            }],
            tools: vec![LanguageModelRequestTool {
                name: "apply_patch".into(),
                description: "Apply a patch".into(),
                input: LanguageModelRequestToolInput::Custom {
                    format: Some(LanguageModelCustomToolFormat::Grammar {
                        syntax: LanguageModelCustomToolGrammarSyntax::Lark,
                        definition: "start: /.+/".into(),
                    }),
                },
                loading: LanguageModelToolLoading::Eager,
            }],
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "custom-model",
            false,
            false,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();
        let serialized = serde_json::to_value(response).unwrap();
        assert_eq!(
            serialized,
            json!({
                "model": "custom-model",
                "input": [
                    {
                        "type": "custom_tool_call",
                        "call_id": "call_abc",
                        "name": "apply_patch",
                        "input": raw_input
                    },
                    {
                        "type": "custom_tool_call_output",
                        "call_id": "call_abc",
                        "output": "ok"
                    }
                ],
                "store": false,
                "stream": true,
                "parallel_tool_calls": false,
                "tools": [
                    {
                        "type": "custom",
                        "name": "apply_patch",
                        "description": "Apply a patch",
                        "format": {
                            "type": "grammar",
                            "syntax": "lark",
                            "definition": "start: /.+/"
                        }
                    }
                ]
            })
        );
    }

    #[test]
    fn into_open_ai_response_replays_encrypted_reasoning_details() {
        let tool_call_id = LanguageModelToolUseId::from("call-42");
        let tool_arguments = "{\"city\":\"Boston\"}".to_string();
        let tool_use = LanguageModelToolUse {
            id: tool_call_id,
            name: Arc::from("get_weather"),
            raw_input: tool_arguments.clone(),
            input: LanguageModelToolUseInput::Json(json!({ "city": "Boston" })),
            is_input_complete: true,
            thought_signature: None,
        };

        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![MessageContent::ToolUse(tool_use)],
                cache: false,
                reasoning_details: Some(Arc::new(json!({
                    "reasoning_items": [
                        {
                            "id": "rs_123",
                            "summary": [
                                {
                                    "type": "summary_text",
                                    "text": "Checked what information is needed."
                                }
                            ],
                            "content": [
                                {
                                    "type": "reasoning_text",
                                    "text": "Internal reasoning text."
                                }
                            ],
                            "encrypted_content": "ENC",
                            "status": "completed",
                        }
                    ]
                }))),
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5",
            true,
            true,
            None,
            Some(ReasoningEffort::Low),
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "reasoning",
                    "id": "rs_123",
                    "summary": [
                        {
                            "type": "summary_text",
                            "text": "Checked what information is needed."
                        }
                    ],
                    "content": [
                        {
                            "type": "reasoning_text",
                            "text": "Internal reasoning text."
                        }
                    ],
                    "encrypted_content": "ENC",
                    "status": "completed"
                },
                {
                    "type": "function_call",
                    "call_id": "call-42",
                    "name": "get_weather",
                    "arguments": tool_arguments
                }
            ])
        );
        assert_eq!(
            serialized["include"],
            json!(["reasoning.encrypted_content"])
        );
        assert_eq!(serialized.get("reasoning"), None);
    }

    #[test]
    fn into_open_ai_response_replays_reasoning_without_encrypted_content() {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![MessageContent::Text("Done.".into())],
                cache: false,
                reasoning_details: Some(Arc::new(json!({
                    "reasoning_items": [
                        {
                            "id": "rs_123",
                            "summary": [],
                            "status": "completed"
                        },
                        {
                            "id": "rs_456",
                            "summary": [],
                            "encrypted_content": "",
                            "status": "completed"
                        }
                    ]
                }))),
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "custom-model",
            false,
            false,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();
        let serialized = serde_json::to_value(&response).unwrap();

        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "reasoning",
                    "id": "rs_123",
                    "summary": [],
                    "status": "completed"
                },
                {
                    "type": "reasoning",
                    "id": "rs_456",
                    "summary": [],
                    "encrypted_content": "",
                    "status": "completed"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Done.",
                            "annotations": []
                        }
                    ]
                }
            ])
        );
    }

    #[test]
    fn into_open_ai_response_omits_reasoning_when_thinking_is_disabled_and_none_is_unsupported() {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: Some("high".into()),
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5",
            true,
            true,
            None,
            Some(ReasoningEffort::Medium),
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(serialized.get("reasoning"), None);
    }

    #[test]
    fn request_conversion_omits_unsupported_temperature() -> Result<()> {
        use ReasoningEffort::{Medium, None as NoReasoning};

        for (model_id, temperature, effort, expected_temperature) in [
            ("gpt-6.1-sol", Some(0.25), None, None),
            ("gpt-6.1-sol", None, None, None),
            ("gpt-6.1-terra", Some(0.25), None, None),
            ("gpt-6.1-terra", Some(0.25), Some(Medium), None),
            ("gpt-6.1-terra", Some(0.25), Some(NoReasoning), Some(0.25)),
            ("gpt-6-astra", Some(0.25), None, None),
            ("gpt-6-astra", None, None, None),
            ("gpt-6-sol", Some(0.25), None, None),
            ("gpt-6-sol", Some(0.25), Some(Medium), None),
            ("gpt-6-sol", Some(0.25), Some(NoReasoning), Some(0.25)),
            ("gpt-6-luna", Some(0.25), None, None),
            ("gpt-6-luna", Some(0.25), Some(Medium), None),
            ("gpt-6-luna", Some(0.25), Some(NoReasoning), Some(0.25)),
            ("gpt-4o-mini", Some(0.25), None, Some(0.25)),
            ("custom-model", Some(0.25), None, Some(0.25)),
        ] {
            let request = LanguageModelRequest {
                temperature,
                thinking_allowed: effort != Some(NoReasoning),
                ..Default::default()
            };
            let response = into_open_ai_response(
                request.clone(),
                model_id,
                true,
                true,
                None,
                effort,
                effort == Some(NoReasoning),
                &OPEN_AI_PROVIDER_ID,
            )?;
            let chat = into_open_ai(
                request,
                model_id,
                true,
                true,
                None,
                ChatCompletionMaxTokensParameter::MaxCompletionTokens,
                effort,
                false,
            )?;
            assert_eq!(
                response.reasoning.as_ref().map(|config| config.effort),
                effort
            );
            assert_eq!(chat.reasoning_effort, effort);

            for (endpoint, serialized) in [
                ("responses", serde_json::to_value(response)?),
                ("chat/completions", serde_json::to_value(chat)?),
            ] {
                assert_eq!(
                    serialized.get("temperature"),
                    expected_temperature.map(serde_json::Value::from).as_ref(),
                    "{endpoint} temperature for {model_id} with {temperature:?}, {effort:?}",
                );
            }
        }
        Ok(())
    }

    #[test]
    fn into_open_ai_response_sets_service_tier_for_speed() -> Result<()> {
        for (speed, expected) in [
            (None, None),
            (Some(Speed::Standard), None),
            (Some(Speed::Fast), Some("priority")),
            (Some(Speed::Ultrafast), Some("ultrafast")),
        ] {
            let request = LanguageModelRequest {
                thread_id: None,
                prompt_cache_key: None,
                prompt_id: None,
                intent: None,
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".into())],
                    cache: false,
                    reasoning_details: None,
                }],
                tools: Vec::new(),
                tool_choice: None,
                stop: Vec::new(),
                temperature: None,
                thinking_allowed: false,
                thinking_effort: None,
                speed,
                compact_at_tokens: None,
                max_output_tokens: None,
            };

            let response = into_open_ai_response(
                request,
                "gpt-5.4",
                true,
                true,
                None,
                None,
                true,
                &OPEN_AI_PROVIDER_ID,
            )
            .unwrap();

            let serialized = serde_json::to_value(&response)?;
            assert_eq!(
                serialized
                    .get("service_tier")
                    .and_then(|value| value.as_str()),
                expected,
                "speed = {speed:?} should produce service_tier = {expected:?}",
            );
        }
        Ok(())
    }

    /// Same as above but for the Chat Completions code path.
    #[test]
    fn into_open_ai_sets_service_tier_for_fast_speed() -> Result<()> {
        for (speed, expected) in [
            (None, None),
            (Some(Speed::Standard), None),
            (Some(Speed::Fast), Some("priority")),
        ] {
            let request = LanguageModelRequest {
                thread_id: None,
                prompt_cache_key: None,
                prompt_id: None,
                intent: None,
                messages: vec![LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello".into())],
                    cache: false,
                    reasoning_details: None,
                }],
                tools: Vec::new(),
                tool_choice: None,
                stop: Vec::new(),
                temperature: None,
                thinking_allowed: false,
                thinking_effort: None,
                speed,
                compact_at_tokens: None,
                max_output_tokens: None,
            };

            let chat = into_open_ai(
                request,
                "gpt-5.4",
                true,
                true,
                None,
                ChatCompletionMaxTokensParameter::MaxCompletionTokens,
                None,
                false,
            )?;

            let serialized = serde_json::to_value(&chat)?;
            assert_eq!(
                serialized
                    .get("service_tier")
                    .and_then(|value| value.as_str()),
                expected,
                "speed = {speed:?} should produce service_tier = {expected:?}",
            );
        }
        Ok(())
    }

    #[test]
    fn into_open_ai_can_send_max_tokens_parameter() -> Result<()> {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        for (requested, model_maximum, expected) in [
            (None, None, None),
            (None, Some(4096), Some(4096)),
            (Some(1024), Some(4096), Some(1024)),
            (Some(8192), Some(4096), Some(4096)),
            (Some(1024), None, Some(1024)),
        ] {
            let mut request = request.clone();
            request.max_output_tokens = requested;
            for (parameter, field, absent_field) in [
                (
                    ChatCompletionMaxTokensParameter::MaxCompletionTokens,
                    "max_completion_tokens",
                    "max_tokens",
                ),
                (
                    ChatCompletionMaxTokensParameter::MaxTokens,
                    "max_tokens",
                    "max_completion_tokens",
                ),
            ] {
                let chat = into_open_ai(
                    request.clone(),
                    "compatible-model",
                    false,
                    false,
                    model_maximum,
                    parameter,
                    None,
                    false,
                )?;
                let serialized = serde_json::to_value(chat)?;
                assert_eq!(serialized[field].as_u64(), expected);
                assert!(serialized.get(absent_field).is_none());
            }

            let response = into_open_ai_response(
                request,
                "gpt-4.1",
                false,
                false,
                model_maximum,
                None,
                false,
                &language_model_core::OPEN_AI_PROVIDER_ID,
            )?;
            assert_eq!(
                serde_json::to_value(response)?["max_output_tokens"].as_u64(),
                expected
            );
        }
        Ok(())
    }

    #[test]
    fn into_open_ai_response_sends_none_reasoning_when_thinking_is_disabled() -> Result<()> {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: Some("high".into()),
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            Some(ReasoningEffort::Medium),
            true,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response)?;
        assert_eq!(serialized["reasoning"], json!({ "effort": "none" }));
        assert_eq!(serialized.get("include"), None);

        Ok(())
    }

    #[test]
    fn into_open_ai_response_uses_default_effort_when_selected_effort_is_none() -> Result<()> {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: true,
            thinking_effort: Some("none".into()),
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            Some(ReasoningEffort::Medium),
            true,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response)?;
        assert_eq!(
            serialized["reasoning"],
            json!({ "effort": "medium", "summary": "auto" })
        );

        Ok(())
    }

    #[test]
    fn into_open_ai_response_replays_assistant_phase() {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![MessageContent::Text("Done.".into())],
                cache: false,
                reasoning_details: Some(Arc::new(json!({
                    "phase": "final_answer",
                    "reasoning_items": [
                        {
                            "id": "rs_123",
                            "summary": [],
                            "encrypted_content": "ENC",
                            "status": "completed"
                        }
                    ]
                }))),
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.3-codex",
            true,
            true,
            None,
            Some(ReasoningEffort::Medium),
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "reasoning",
                    "id": "rs_123",
                    "summary": [],
                    "encrypted_content": "ENC",
                    "status": "completed"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "Done.", "annotations": [] }
                    ],
                    "phase": "final_answer"
                }
            ])
        );
    }

    #[test]
    fn into_open_ai_response_deduplicates_replayed_reasoning_items() {
        let first_reasoning_details = json!({
            "phase": "final_answer",
            "reasoning_items": [
                {
                    "id": "rs_123",
                    "summary": [],
                    "encrypted_content": "ENC_OLD",
                    "status": "in_progress"
                }
            ]
        });
        let second_reasoning_details = json!({
            "phase": "final_answer",
            "reasoning_items": [
                {
                    "id": "rs_123",
                    "summary": [
                        {
                            "type": "summary_text",
                            "text": "Later metadata has the complete summary."
                        }
                    ],
                    "encrypted_content": "ENC_NEW",
                    "status": "completed"
                }
            ]
        });
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Text("First.".into())],
                    cache: false,
                    reasoning_details: Some(Arc::new(first_reasoning_details)),
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Text("Second.".into())],
                    cache: false,
                    reasoning_details: Some(Arc::new(second_reasoning_details)),
                },
            ],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.3-codex",
            true,
            true,
            None,
            Some(ReasoningEffort::Medium),
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "reasoning",
                    "id": "rs_123",
                    "summary": [
                        {
                            "type": "summary_text",
                            "text": "Later metadata has the complete summary."
                        }
                    ],
                    "encrypted_content": "ENC_NEW",
                    "status": "completed"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "First.", "annotations": [] }
                    ],
                    "phase": "final_answer"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "Second.", "annotations": [] }
                    ],
                    "phase": "final_answer"
                }
            ])
        );
    }

    #[test]
    fn into_open_ai_response_replays_reasoning_details_but_not_thinking_text() {
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    MessageContent::Thinking {
                        text: "This is a reasoning summary, not assistant output.".into(),
                        signature: None,
                    },
                    MessageContent::Text("This is visible assistant output.".into()),
                ],
                cache: false,
                reasoning_details: Some(Arc::new(json!({
                    "reasoning_items": [
                        {
                            "id": "rs_123",
                            "summary": [
                                {
                                    "type": "summary_text",
                                    "text": "This is the reasoning summary to preserve."
                                }
                            ],
                            "encrypted_content": "ENC",
                            "status": "completed"
                        }
                    ]
                }))),
            }],
            tools: Vec::new(),
            tool_choice: None,
            stop: Vec::new(),
            temperature: None,
            thinking_allowed: false,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let response = into_open_ai_response(
            request,
            "custom-model",
            false,
            false,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();
        let serialized = serde_json::to_value(&response).unwrap();

        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "reasoning",
                    "id": "rs_123",
                    "summary": [
                        {
                            "type": "summary_text",
                            "text": "This is the reasoning summary to preserve."
                        }
                    ],
                    "encrypted_content": "ENC",
                    "status": "completed"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "This is visible assistant output.",
                            "annotations": []
                        }
                    ]
                }
            ])
        );
        assert_eq!(
            serialized["include"],
            json!(["reasoning.encrypted_content"])
        );
    }

    #[test]
    fn responses_stream_maps_tool_calls() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("{\"city\":\"Bos")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                item_id: "item_fn".into(),
                output_index: 0,
                delta: "ton\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 0,
                arguments: "{\"city\":\"Boston\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(mapped.len(), 3);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                is_input_complete: false,
                ..
            })
        ));
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                ref id,
                ref name,
                ref raw_input,
                is_input_complete: true,
                ..
            }) if id.to_string() == "call_123"
                && name.as_ref() == "get_weather"
                && raw_input == "{\"city\":\"Boston\"}"
        ));
        assert!(matches!(
            mapped[2],
            LanguageModelCompletionEvent::Stop(StopReason::ToolUse)
        ));
    }

    #[test]
    fn responses_stream_uses_max_tokens_stop_reason() {
        let events = vec![ResponsesStreamEvent::Incomplete {
            response: ResponseSummary {
                incomplete_details: Some(ResponseIncompleteDetails {
                    reason: Some("max_tokens".into()),
                }),
                usage: Some(ResponseUsage {
                    input_tokens: Some(10),
                    output_tokens: Some(20),
                    total_tokens: Some(30),
                    ..Default::default()
                }),
                ..Default::default()
            },
        }];

        let mapped = map_response_events(events);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::UsageUpdate(TokenUsage {
                input_tokens: 10,
                output_tokens: 20,
                ..
            })
        ));
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::Stop(StopReason::MaxTokens)
        ));
    }

    #[test]
    fn responses_stream_failed_preserves_provider_rejection() {
        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(ResponsesStreamEvent::Failed {
            response: ResponseSummary {
                status: Some("failed".into()),
                error: Some(ResponseError {
                    code: Some("server_error".into()),
                    error_type: None,
                    message: "The model failed to generate a response.".into(),
                    param: None,
                }),
                ..Default::default()
            },
        });

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                provider,
                status: None,
                code: Some(code),
                message,
                retry_after: None,
                ..
            } if provider == OPEN_AI_PROVIDER_NAME
                && code == "server_error"
                && message == "The model failed to generate a response."
        ));
    }

    #[test]
    fn responses_stream_deserializes_documented_error_event() {
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "error",
            "code": "ERR_SOMETHING",
            "message": "Something went wrong",
            "param": null,
            "sequence_number": 1
        }))
        .expect("documented error event");

        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(event);

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                provider,
                status: None,
                code: Some(code),
                message,
                retry_after: None,
                ..
            } if provider == OPEN_AI_PROVIDER_NAME
                && code == "ERR_SOMETHING"
                && message == "Something went wrong"
        ));
    }

    #[test]
    fn responses_stream_preserves_nested_cyber_policy_rejection() {
        // In practice the Responses API often nests error fields under an
        // `error` object even though the public spec documents them at the top
        // level. Make sure we don't lose the message and code in that case.
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": "cyber_policy",
                "message": "This content was flagged as potentially violating our terms of use.",
                "param": "input"
            },
            "sequence_number": 2
        }))
        .expect("nested error event");

        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(event);

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                provider,
                status: None,
                code: Some(code),
                message,
                retry_after: None,
                category: ProviderErrorCategory::ContentPolicy,
            } if provider == OPEN_AI_PROVIDER_NAME
                && code == "cyber_policy"
                && message == "This content was flagged as potentially violating our terms of use."
        ));
    }

    #[test]
    fn responses_stream_preserves_and_classifies_type_without_code() {
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "error",
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "plus"
            }
        }))
        .expect("nested usage limit error event");

        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(event);

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                code: Some(code),
                message,
                category: ProviderErrorCategory::PaymentRequired,
                ..
            } if code == "usage_limit_reached"
                && message == "The usage limit has been reached"
        ));
    }

    #[test]
    fn responses_stream_maps_billing_codes_to_payment_required() {
        for code in [
            "billing_error",
            "payment_required_error",
            "credit_balance_exhausted",
            "insufficient_quota",
            "organization_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "organization_usage_limit_exceeded",
        ] {
            assert_eq!(
                response_error_category(Some(code), None, None, ""),
                ProviderErrorCategory::PaymentRequired,
                "{code}"
            );
        }
    }

    #[test]
    fn responses_stream_uses_known_type_when_code_is_unknown() {
        assert_eq!(
            response_error_category(
                Some("provider_specific_code"),
                Some("usage_limit_reached"),
                Some(StatusCode::TOO_MANY_REQUESTS),
                "",
            ),
            ProviderErrorCategory::PaymentRequired
        );
    }

    #[test]
    fn responses_stream_maps_invalid_prompt_to_content_policy() {
        assert_eq!(
            response_error_category(Some("invalid_prompt"), None, None, ""),
            ProviderErrorCategory::ContentPolicy
        );
    }

    #[test]
    fn responses_stream_maps_overload_codes_to_overloaded() {
        for code in ["overloaded_error", "server_is_overloaded", "slow_down"] {
            assert_eq!(
                response_error_category(Some(code), None, None, ""),
                ProviderErrorCategory::Overloaded,
                "{code}"
            );
        }
    }

    #[test]
    fn responses_stream_maps_context_length_exceeded_to_prompt_too_large() {
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "code": "context_length_exceeded",
                "message": "Your input exceeds the context window of this model. Please adjust your input and try again.",
                "param": "input"
            },
            "sequence_number": 2
        }))
        .expect("nested error event");

        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(event);

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                category: ProviderErrorCategory::PromptTooLarge { tokens: None },
                ..
            }
        ));
    }

    #[test]
    fn responses_stream_maps_failed_context_length_exceeded_to_prompt_too_large() {
        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(ResponsesStreamEvent::Failed {
            response: ResponseSummary {
                status: Some("failed".into()),
                error: Some(ResponseError {
                    code: Some("context_length_exceeded".into()),
                    error_type: None,
                    message: "Your input exceeds the context window of this model.".into(),
                    param: Some("input".into()),
                }),
                ..Default::default()
            },
        });

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                category: ProviderErrorCategory::PromptTooLarge { tokens: None },
                ..
            }
        ));
    }

    #[test]
    fn responses_stream_deserializes_response_error_event() {
        let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "response.error",
            "error": {
                "code": "invalid_request_error",
                "message": "Invalid request."
            }
        }))
        .expect("response error event");

        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let mapped = mapper.map_event(event);

        assert_eq!(mapped.len(), 1);
        let error = mapped.into_iter().next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            LanguageModelCompletionError::ProviderRejection {
                provider,
                status: None,
                code: Some(code),
                message,
                retry_after: None,
                ..
            } if provider == OPEN_AI_PROVIDER_NAME
                && code == "invalid_request_error"
                && message == "Invalid request."
        ));
    }

    #[test]
    fn responses_stream_maps_refusal_events_to_refusal_stop() {
        let delta = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "response.refusal.delta",
            "item_id": "msg_123",
            "output_index": 0,
            "content_index": 0,
            "delta": "I can't help",
            "sequence_number": 1
        }))
        .expect("documented refusal delta event");
        let done = serde_json::from_value::<ResponsesStreamEvent>(json!({
            "type": "response.refusal.done",
            "item_id": "msg_123",
            "output_index": 0,
            "content_index": 0,
            "refusal": "I can't help with that.",
            "sequence_number": 2
        }))
        .expect("documented refusal done event");

        let mapped = map_response_events(vec![
            delta,
            done,
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ]);

        assert_eq!(mapped.len(), 1);
        assert!(matches!(
            &mapped[0],
            LanguageModelCompletionEvent::Stop(StopReason::Refusal(Some(details)))
                if details.reason == "refusal" && details.categories.is_empty()
        ));
    }

    #[test]
    fn responses_content_filter_preserves_structured_reason() {
        let mapped = map_response_events(vec![
            serde_json::from_value(json!({
                "type": "response.incomplete",
                "response": {
                    "incomplete_details": {"reason": "content_filter"},
                    "output": [{"type":"message","content":[{"type":"refusal","refusal":"Declined"}]}]
                }
            }))
            .unwrap(),
        ]);
        assert_eq!(
            mapped,
            vec![LanguageModelCompletionEvent::Stop(StopReason::Refusal(
                Some(language_model_core::RefusalDetails {
                    reason: "content_filter".into(),
                    categories: Vec::new(),
                    stage: Some(language_model_core::RefusalStage::Output),
                })
            )),]
        );
    }

    #[test]
    fn responses_stream_maps_refusal_output_to_refusal_stop() {
        let mapped = map_response_events(vec![ResponsesStreamEvent::Completed {
            response: ResponseSummary {
                output: vec![ResponseOutputItem::Message(ResponseOutputMessage {
                    id: Some("msg_123".into()),
                    role: Some("assistant".into()),
                    status: Some("completed".into()),
                    content: vec![json!({
                        "type": "refusal",
                        "refusal": "I can't help with that."
                    })],
                    phase: None,
                })],
                ..Default::default()
            },
        }]);

        assert_eq!(mapped.len(), 1);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::Stop(StopReason::Refusal(_))
        ));
    }

    #[test]
    fn responses_stream_handles_multiple_tool_calls() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn1", Some("{\"city\":\"NYC\"}")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn1".into(),
                output_index: 0,
                arguments: "{\"city\":\"NYC\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 1,
                sequence_number: None,
                item: response_item_function_call("item_fn2", Some("{\"city\":\"LA\"}")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn2".into(),
                output_index: 1,
                arguments: "{\"city\":\"LA\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(mapped.len(), 3);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse { ref raw_input, .. })
            if raw_input == "{\"city\":\"NYC\"}"
        ));
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse { ref raw_input, .. })
            if raw_input == "{\"city\":\"LA\"}"
        ));
        assert!(matches!(
            mapped[2],
            LanguageModelCompletionEvent::Stop(StopReason::ToolUse)
        ));
    }

    #[test]
    fn responses_stream_handles_mixed_text_and_tool_calls() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_message("msg_123"),
            },
            ResponsesStreamEvent::OutputTextDelta {
                item_id: "msg_123".into(),
                output_index: 0,
                content_index: Some(0),
                delta: "Let me check that".into(),
            },
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 1,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("{\"query\":\"test\"}")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 1,
                arguments: "{\"query\":\"test\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::StartMessage { .. }
        ));
        assert!(
            matches!(mapped[1], LanguageModelCompletionEvent::Text(ref text) if text == "Let me check that")
        );
        assert!(
            matches!(mapped[2], LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse { ref raw_input, .. }) if raw_input == "{\"query\":\"test\"}")
        );
        assert!(matches!(
            mapped[3],
            LanguageModelCompletionEvent::Stop(StopReason::ToolUse)
        ));
    }

    #[test]
    fn responses_stream_handles_json_parse_error() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("{invalid json")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 0,
                arguments: "{invalid json".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::ToolUseJsonParseError { ref raw_input, .. }
            if raw_input.as_ref() == "{invalid json"
        ));
    }

    #[test]
    fn responses_stream_handles_incomplete_function_call() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("{\"city\":")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                item_id: "item_fn".into(),
                output_index: 0,
                delta: "\"Boston\"".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Incomplete {
                response: ResponseSummary {
                    incomplete_details: Some(ResponseIncompleteDetails {
                        reason: Some("max_tokens".into()),
                    }),
                    output: vec![response_item_function_call(
                        "item_fn",
                        Some("{\"city\":\"Boston\"}"),
                    )],
                    ..Default::default()
                },
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(mapped.len(), 3);
        assert!(matches!(
            mapped[0],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                is_input_complete: false,
                ..
            })
        ));
        assert!(
            matches!(mapped[1], LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse { ref raw_input, is_input_complete: true, .. }) if raw_input == "{\"city\":\"Boston\"}")
        );
        assert!(matches!(
            mapped[2],
            LanguageModelCompletionEvent::Stop(StopReason::MaxTokens)
        ));
    }

    #[test]
    fn responses_stream_incomplete_does_not_duplicate_tool_calls() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("{\"city\":\"Boston\"}")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 0,
                arguments: "{\"city\":\"Boston\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Incomplete {
                response: ResponseSummary {
                    incomplete_details: Some(ResponseIncompleteDetails {
                        reason: Some("max_tokens".into()),
                    }),
                    output: vec![response_item_function_call(
                        "item_fn",
                        Some("{\"city\":\"Boston\"}"),
                    )],
                    ..Default::default()
                },
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(mapped.len(), 2);
        assert!(
            matches!(mapped[0], LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse { ref raw_input, .. }) if raw_input == "{\"city\":\"Boston\"}")
        );
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::Stop(StopReason::MaxTokens)
        ));
    }

    #[test]
    fn responses_stream_handles_empty_tool_arguments() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: response_item_function_call("item_fn", Some("")),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 0,
                arguments: "".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert_eq!(mapped.len(), 2);
        assert!(matches!(
            &mapped[0],
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                id, name, raw_input, input, ..
            }) if id.to_string() == "call_123"
                && name.as_ref() == "get_weather"
                && raw_input == ""
                && matches!(input, LanguageModelToolUseInput::Json(value) if value.as_object().is_some_and(|object| object.is_empty()))
        ));
        assert!(matches!(
            mapped[1],
            LanguageModelCompletionEvent::Stop(StopReason::ToolUse)
        ));
    }

    #[test]
    fn responses_stream_emits_partial_tool_use_events() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::FunctionCall(
                    crate::responses::ResponseFunctionToolCall {
                        id: Some("item_fn".to_string()),
                        status: Some("in_progress".to_string()),
                        name: Some("get_weather".to_string()),
                        call_id: Some("call_abc".to_string()),
                        arguments: String::new(),
                    },
                ),
            },
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                item_id: "item_fn".into(),
                output_index: 0,
                delta: "{\"city\":\"Bos".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::FunctionCallArgumentsDelta {
                item_id: "item_fn".into(),
                output_index: 0,
                delta: "ton\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::FunctionCallArgumentsDone {
                item_id: "item_fn".into(),
                output_index: 0,
                arguments: "{\"city\":\"Boston\"}".into(),
                sequence_number: None,
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert!(mapped.len() >= 3);

        let complete_tool_use = mapped.iter().find(|e| {
            matches!(
                e,
                LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                    is_input_complete: true,
                    ..
                })
            )
        });
        assert!(
            complete_tool_use.is_some(),
            "should have a complete tool use event"
        );

        let tool_uses: Vec<_> = mapped
            .iter()
            .filter(|e| matches!(e, LanguageModelCompletionEvent::ToolUse(_)))
            .collect();
        assert!(
            tool_uses.len() >= 2,
            "should have at least one partial and one complete event"
        );
        assert!(matches!(
            tool_uses.last().unwrap(),
            LanguageModelCompletionEvent::ToolUse(LanguageModelToolUse {
                is_input_complete: true,
                ..
            })
        ));
    }

    #[test]
    fn responses_stream_maps_reasoning_summary_deltas() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    vec![],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::ReasoningSummaryPartAdded {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 0,
            },
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 0,
                delta: "Thinking about".into(),
            },
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 0,
                delta: " the answer".into(),
            },
            ResponsesStreamEvent::ReasoningSummaryTextDone {
                item_id: "rs_123".into(),
                output_index: 0,
                text: "Thinking about the answer".into(),
            },
            ResponsesStreamEvent::ReasoningSummaryPartDone {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 0,
            },
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 1,
                delta: "Second part".into(),
            },
            ResponsesStreamEvent::ReasoningSummaryTextDone {
                item_id: "rs_123".into(),
                output_index: 0,
                text: "Second part".into(),
            },
            ResponsesStreamEvent::ReasoningSummaryPartDone {
                item_id: "rs_123".into(),
                output_index: 0,
                summary_index: 1,
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    vec![
                        ReasoningSummaryPart::SummaryText {
                            text: "Thinking about the answer".into(),
                        },
                        ReasoningSummaryPart::SummaryText {
                            text: "Second part".into(),
                        },
                    ],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 1,
                sequence_number: None,
                item: response_item_message("msg_456"),
            },
            ResponsesStreamEvent::OutputTextDelta {
                item_id: "msg_456".into(),
                output_index: 1,
                content_index: Some(0),
                delta: "The answer is 42".into(),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);

        let thinking_events: Vec<_> = mapped
            .iter()
            .filter(|e| matches!(e, LanguageModelCompletionEvent::Thinking { .. }))
            .collect();
        assert_eq!(
            thinking_events.len(),
            4,
            "expected 4 thinking events, got {:?}",
            thinking_events
        );
        assert!(
            matches!(&thinking_events[0], LanguageModelCompletionEvent::Thinking { text, .. } if text == "Thinking about")
        );
        assert!(
            matches!(&thinking_events[1], LanguageModelCompletionEvent::Thinking { text, .. } if text == " the answer")
        );
        assert!(
            matches!(&thinking_events[2], LanguageModelCompletionEvent::Thinking { text, .. } if text == "\n\n"),
            "expected separator between summary parts"
        );
        assert!(
            matches!(&thinking_events[3], LanguageModelCompletionEvent::Thinking { text, .. } if text == "Second part")
        );

        assert!(mapped.iter().any(
            |e| matches!(e, LanguageModelCompletionEvent::Text(t) if t == "The answer is 42")
        ));
    }

    #[test]
    fn responses_stream_separates_reasoning_summary_items() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_1",
                    vec![],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::ReasoningSummaryPartAdded {
                item_id: "rs_1".into(),
                output_index: 0,
                summary_index: 0,
            },
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id: "rs_1".into(),
                output_index: 0,
                summary_index: 0,
                delta: "**First item**".into(),
            },
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 1,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_2",
                    vec![],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::ReasoningSummaryPartAdded {
                item_id: "rs_2".into(),
                output_index: 1,
                summary_index: 0,
            },
            ResponsesStreamEvent::ReasoningSummaryTextDelta {
                item_id: "rs_2".into(),
                output_index: 1,
                summary_index: 0,
                delta: "**Second item**".into(),
            },
        ];

        let mapped = map_response_events(events);
        let thinking = mapped
            .into_iter()
            .filter_map(|event| match event {
                LanguageModelCompletionEvent::Thinking { text, signature: _ } => Some(text),
                _ => None,
            })
            .collect::<String>();

        assert_eq!(thinking, "**First item**\n\n**Second item**");
    }

    #[test]
    fn responses_stream_maps_reasoning_from_done_only() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_789",
                    vec![],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_789",
                    vec![ReasoningSummaryPart::SummaryText {
                        text: "Summary without deltas".into(),
                    }],
                    None,
                    None,
                )),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        assert!(
            !mapped
                .iter()
                .any(|e| matches!(e, LanguageModelCompletionEvent::Thinking { .. })),
            "OutputItemDone reasoning should not produce Thinking events"
        );
    }

    #[test]
    fn responses_stream_preserves_encrypted_reasoning_details() {
        let mut reasoning_item = response_reasoning_item(
            "rs_123",
            vec![ReasoningSummaryPart::SummaryText {
                text: "Checked what information is needed.".into(),
            }],
            Some("ENC"),
            Some("completed".into()),
        );
        reasoning_item.content = vec![crate::responses::ReasoningContentPart::ReasoningText {
            text: "Internal reasoning text.".into(),
        }];

        let events = vec![
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(reasoning_item),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        let details = mapped
            .iter()
            .find_map(|event| match event {
                LanguageModelCompletionEvent::ReasoningDetails(details) => Some(details),
                _ => None,
            })
            .expect("reasoning details");

        assert_eq!(
            details,
            &json!({
                "reasoning_items": [
                    {
                        "id": "rs_123",
                        "summary": [
                            {
                                "type": "summary_text",
                                "text": "Checked what information is needed."
                            }
                        ],
                        "content": [
                            {
                                "type": "reasoning_text",
                                "text": "Internal reasoning text."
                            }
                        ],
                        "encrypted_content": "ENC",
                        "status": "completed",
                    }
                ]
            })
        );
    }

    #[test]
    fn responses_stream_replaces_reasoning_details_with_same_id() {
        let events = vec![
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    Vec::new(),
                    Some("ENC_OLD"),
                    Some("in_progress".into()),
                )),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    vec![ReasoningSummaryPart::SummaryText {
                        text: "Finished reasoning.".into(),
                    }],
                    Some("ENC_NEW"),
                    Some("completed".into()),
                )),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        let details = mapped
            .iter()
            .filter_map(|event| match event {
                LanguageModelCompletionEvent::ReasoningDetails(details) => Some(details),
                _ => None,
            })
            .next_back()
            .expect("reasoning details");

        assert_eq!(
            details,
            &json!({
                "reasoning_items": [
                    {
                        "id": "rs_123",
                        "summary": [
                            {
                                "type": "summary_text",
                                "text": "Finished reasoning."
                            }
                        ],
                        "encrypted_content": "ENC_NEW",
                        "status": "completed"
                    }
                ]
            })
        );
    }

    #[test]
    fn responses_stream_reemits_reasoning_details_after_phase_less_message_start() {
        let events = vec![
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    Vec::new(),
                    Some("ENC"),
                    Some("completed".into()),
                )),
            },
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 1,
                sequence_number: None,
                item: ResponseOutputItem::Message(ResponseOutputMessage {
                    id: Some("msg_123".into()),
                    role: Some("assistant".into()),
                    status: Some("in_progress".into()),
                    content: vec![],
                    phase: None,
                }),
            },
            ResponsesStreamEvent::OutputTextDelta {
                item_id: "msg_123".into(),
                output_index: 1,
                content_index: Some(0),
                delta: "Hello".into(),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        let start_message_index = mapped
            .iter()
            .position(|event| matches!(event, LanguageModelCompletionEvent::StartMessage { .. }))
            .expect("start message");
        let details = mapped
            .iter()
            .skip(start_message_index + 1)
            .find_map(|event| match event {
                LanguageModelCompletionEvent::ReasoningDetails(details) => Some(details),
                _ => None,
            })
            .expect("reasoning details after start message");

        assert_eq!(
            details,
            &json!({
                "reasoning_items": [
                    {
                        "id": "rs_123",
                        "summary": [],
                        "encrypted_content": "ENC",
                        "status": "completed"
                    }
                ]
            })
        );
    }

    #[test]
    fn responses_stream_preserves_assistant_phase_with_reasoning_details() {
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: ResponseOutputItem::Message(ResponseOutputMessage {
                    id: Some("msg_123".into()),
                    role: Some("assistant".into()),
                    status: Some("in_progress".into()),
                    content: vec![],
                    phase: Some("commentary".into()),
                }),
            },
            ResponsesStreamEvent::OutputTextDelta {
                item_id: "msg_123".into(),
                output_index: 0,
                content_index: Some(0),
                delta: "I will inspect the workspace.".into(),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 1,
                sequence_number: None,
                item: ResponseOutputItem::Reasoning(response_reasoning_item(
                    "rs_123",
                    Vec::new(),
                    Some("ENC"),
                    Some("completed".into()),
                )),
            },
            ResponsesStreamEvent::Completed {
                response: ResponseSummary::default(),
            },
        ];

        let mapped = map_response_events(events);
        let details = mapped
            .iter()
            .filter_map(|event| match event {
                LanguageModelCompletionEvent::ReasoningDetails(details) => Some(details),
                _ => None,
            })
            .next_back()
            .expect("reasoning details");

        assert_eq!(
            details,
            &json!({
                "phase": "commentary",
                "reasoning_items": [
                    {
                        "id": "rs_123",
                        "summary": [],
                        "encrypted_content": "ENC",
                        "status": "completed"
                    }
                ]
            })
        );
    }

    #[test]
    fn into_open_ai_interleaved_reasoning() {
        let tool_use_id = LanguageModelToolUseId::from("call-1");
        let tool_input = json!({"query": "foo"});
        let tool_arguments = serde_json::to_string(&tool_input).unwrap();
        let tool_use = LanguageModelToolUse {
            id: tool_use_id.clone(),
            name: Arc::from("search"),
            raw_input: tool_arguments.clone(),
            input: LanguageModelToolUseInput::Json(tool_input),
            is_input_complete: true,
            thought_signature: Some("thought-signature".into()),
        };
        let tool_result = LanguageModelToolResult {
            tool_use_id: tool_use_id,
            tool_name: Arc::from("search"),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from("result"))],
            output: None,
            loaded_tools: Vec::new(),
        };
        let request = LanguageModelRequest {
            thread_id: None,
            prompt_cache_key: None,
            prompt_id: None,
            intent: None,
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("search for something".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Thinking {
                            text: "I should search".into(),
                            signature: None,
                        },
                        MessageContent::Text("Searching now.".into()),
                        MessageContent::ToolUse(tool_use),
                    ],
                    cache: false,
                    reasoning_details: Some(Arc::new(json!([{
                        "id": "reasoning-1",
                        "type": "reasoning.encrypted",
                        "data": "encrypted"
                    }]))),
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::ToolResult(tool_result)],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            tools: vec![],
            tool_choice: None,
            stop: vec![],
            temperature: None,
            thinking_allowed: true,
            thinking_effort: None,
            speed: None,
            compact_at_tokens: None,
            max_output_tokens: None,
        };

        let result = into_open_ai(
            request.clone(),
            "model",
            false,
            false,
            None,
            ChatCompletionMaxTokensParameter::MaxCompletionTokens,
            None,
            true,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap()["messages"],
            json!([
                {"role": "user", "content": "search for something"},
                {
                    "role": "assistant",
                    "content": "Searching now.",
                    "tool_calls": [{"id": "call-1", "type": "function", "function": {"name": "search", "arguments": tool_arguments, "thought_signature": "thought-signature"}}],
                    "reasoning_content": "I should search",
                    "reasoning_details": [{
                        "id": "reasoning-1",
                        "type": "reasoning.encrypted",
                        "data": "encrypted"
                    }]
                },
                {"role": "tool", "content": "result", "tool_call_id": "call-1"}
            ])
        );

        let result = into_open_ai(
            request,
            "model",
            false,
            false,
            None,
            ChatCompletionMaxTokensParameter::MaxCompletionTokens,
            None,
            false,
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(&result).unwrap()["messages"],
            json!([
                {"role": "user", "content": "search for something"},
                {
                    "role": "assistant",
                    "content": "Searching now.",
                    "tool_calls": [{"id": "call-1", "type": "function", "function": {"name": "search", "arguments": tool_arguments}}]
                },
                {"role": "tool", "content": "result", "tool_call_id": "call-1"}
            ])
        );
    }

    #[test]
    fn into_open_ai_response_prepends_provider_input_unchanged() {
        let provider_input = json!([
            {
                "type": "message",
                "role": "user",
                "content": "Retained user context.",
                "provider_extension": {"preserve": true}
            },
            {
                "type": "compaction",
                "id": "cmp_manual",
                "encrypted_content": "opaque-state"
            }
        ]);
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Compaction(CompactedContext::ProviderState(
                        provider_compaction_state_from_items(
                            OPEN_AI_PROVIDER_ID,
                            provider_input.as_array().unwrap().clone(),
                        )
                        .unwrap(),
                    ))],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Continue.".into())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.4",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&response).unwrap()["input"],
            json!([
                {
                    "type": "message",
                    "role": "user",
                    "content": "Retained user context.",
                    "provider_extension": {"preserve": true}
                },
                {
                    "type": "compaction",
                    "id": "cmp_manual",
                    "encrypted_content": "opaque-state"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Continue."}]
                }
            ])
        );
    }

    #[test]
    fn open_ai_response_converts_to_compact_request_with_supported_controls() {
        let request = LanguageModelRequest {
            thread_id: Some("thread-123".to_string()),
            messages: [
                (Role::System, "Preserve implementation details."),
                (Role::User, "Retain this context."),
            ]
            .into_iter()
            .map(|(role, text)| LanguageModelRequestMessage {
                role,
                content: vec![MessageContent::Text(text.into())],
                cache: false,
                reasoning_details: None,
            })
            .collect(),
            speed: Some(Speed::Fast),
            compact_at_tokens: Some(100_000),
            ..Default::default()
        };

        let compact_request = into_open_ai_response(
            request,
            "gpt-5.4",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap()
        .into_compact_request();

        assert_eq!(
            serde_json::to_value(compact_request).unwrap(),
            json!({
                "model": "gpt-5.4",
                "input": [
                    {
                        "type": "message",
                        "role": "developer",
                        "content": [{"type": "input_text", "text": "Preserve implementation details."}]
                    },
                    {
                        "type": "message",
                        "role": "user",
                        "content": [{"type": "input_text", "text": "Retain this context."}]
                    }
                ],
                "prompt_cache_key": "thread-123",
                "service_tier": "priority"
            })
        );
    }

    #[test]
    fn into_open_ai_response_maps_compact_at_tokens_to_context_management() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            compact_at_tokens: Some(100_000),
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&response).unwrap()["context_management"],
            json!([{ "type": "compaction", "compact_threshold": 100_000 }])
        );
    }

    #[test]
    fn into_open_ai_response_omits_context_management_without_compact_at_tokens() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::User,
                content: vec![MessageContent::Text("Hello".into())],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        assert!(
            serde_json::to_value(&response)
                .unwrap()
                .get("context_management")
                .is_none()
        );
    }

    #[test]
    fn into_open_ai_response_replays_provider_compaction_block() {
        let state = provider_compaction_state_from_items(
            OPEN_AI_PROVIDER_ID,
            vec![json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "encrypted-blob"
            })],
        )
        .unwrap();
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![
                    MessageContent::Compaction(CompactedContext::ProviderState(state)),
                    MessageContent::Text("Done.".into()),
                ],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&response).unwrap()["input"],
            json!([
                {
                    "type": "compaction",
                    "id": "cmp_1",
                    "encrypted_content": "encrypted-blob"
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "Done.", "annotations": [] }
                    ]
                }
            ])
        );
    }

    #[test]
    fn into_open_ai_response_keeps_system_updates_as_developer_items() {
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("You are a coding assistant.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Hello.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("Prefer terse answers.".into())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert!(serialized.get("instructions").is_none());
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        { "type": "input_text", "text": "You are a coding assistant." }
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "Hello." }
                    ]
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        { "type": "input_text", "text": "Prefer terse answers." }
                    ]
                }
            ])
        );
    }

    /// Replaying provider compaction state must not discard the current system prompt.
    #[test]
    fn into_open_ai_response_prepends_system_prompt_to_compaction_replay() {
        let state = provider_compaction_state_from_items(
            OPEN_AI_PROVIDER_ID,
            vec![json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "encrypted-blob"
            })],
        )
        .unwrap();
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text("Current system prompt.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Old context.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![MessageContent::Compaction(CompactedContext::ProviderState(
                        state,
                    ))],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Continue.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::System,
                    content: vec![MessageContent::Text(
                        "Use the updated project context.".into(),
                    )],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap();

        let serialized = serde_json::to_value(&response).unwrap();
        assert!(serialized.get("instructions").is_none());
        assert_eq!(
            serialized["input"],
            json!([
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        { "type": "input_text", "text": "Current system prompt." }
                    ]
                },
                {
                    "type": "compaction",
                    "id": "cmp_1",
                    "encrypted_content": "encrypted-blob"
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_text", "text": "Continue." }
                    ]
                },
                {
                    "type": "message",
                    "role": "developer",
                    "content": [
                        { "type": "input_text", "text": "Use the updated project context." }
                    ]
                }
            ])
        );
    }

    #[test]
    fn into_open_ai_response_rejects_malformed_provider_compaction_state() {
        let request = LanguageModelRequest {
            messages: vec![LanguageModelRequestMessage {
                role: Role::Assistant,
                content: vec![MessageContent::Compaction(CompactedContext::ProviderState(
                    language_model_core::ProviderCompactionState::new(
                        language_model_core::OPEN_AI_PROVIDER_ID,
                        crate::responses::COMPACTION_STATE_FORMAT,
                        "not valid JSON",
                    ),
                ))],
                cache: false,
                reasoning_details: None,
            }],
            ..Default::default()
        };

        let error = into_open_ai_response(
            request,
            "gpt-5.1",
            true,
            true,
            None,
            None,
            false,
            &OPEN_AI_PROVIDER_ID,
        )
        .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("malformed OpenAI compaction state payload")
        );
    }

    #[test]
    fn into_open_ai_response_ignores_compaction_state_owned_by_another_backend() {
        // Several backends share this request conversion (OpenAI itself,
        // OpenAI-compatible endpoints, Codex, Mantle), but an encrypted
        // compaction item is only decryptable by the backend that produced
        // it. Replaying OpenAI-owned state through a different backend would
        // discard the entire transcript in exchange for an opaque blob that
        // backend cannot read, so the state must be ignored and the full
        // transcript replayed instead.
        let state = provider_compaction_state_from_items(
            OPEN_AI_PROVIDER_ID,
            vec![json!({
                "type": "compaction",
                "id": "cmp_1",
                "encrypted_content": "encrypted-blob"
            })],
        )
        .unwrap();
        let request = LanguageModelRequest {
            messages: vec![
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Set up the project.".into())],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::Assistant,
                    content: vec![
                        MessageContent::Compaction(CompactedContext::ProviderState(state)),
                        MessageContent::Text("Done.".into()),
                    ],
                    cache: false,
                    reasoning_details: None,
                },
                LanguageModelRequestMessage {
                    role: Role::User,
                    content: vec![MessageContent::Text("Continue.".into())],
                    cache: false,
                    reasoning_details: None,
                },
            ],
            ..Default::default()
        };

        let response = into_open_ai_response(
            request,
            "compatible-model",
            true,
            true,
            None,
            None,
            false,
            &LanguageModelProviderId::new("my-compatible-endpoint"),
        )
        .unwrap();

        assert_eq!(
            serde_json::to_value(&response).unwrap()["input"],
            json!([
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Set up the project." }]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [
                        { "type": "output_text", "text": "Done.", "annotations": [] }
                    ]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "Continue." }]
                }
            ])
        );
    }

    #[test]
    fn responses_stream_stamps_compaction_state_with_owning_backend() {
        let owner = LanguageModelProviderId::new("my-compatible-endpoint");
        let mut mapper = OpenAiResponseEventMapper::new(owner.clone());
        let item: ResponseOutputItem = serde_json::from_value(json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "encrypted-blob"
        }))
        .unwrap();

        let mut events = mapper.map_event(ResponsesStreamEvent::OutputItemDone {
            output_index: 0,
            sequence_number: None,
            item,
        });

        let Some(Ok(LanguageModelCompletionEvent::Compaction(CompactionUpdate::Finished(
            CompactedContext::ProviderState(state),
        )))) = events.pop()
        else {
            panic!("expected finished provider compaction state");
        };
        assert_eq!(state.provider_id(), &owner);
        assert!(
            crate::responses::provider_compaction_items(&state, &owner)
                .unwrap()
                .is_some()
        );
        // OpenAI proper must not attempt to replay a window produced by a
        // different backend's infrastructure.
        assert_eq!(
            crate::responses::provider_compaction_items(&state, &OPEN_AI_PROVIDER_ID).unwrap(),
            None
        );
    }

    #[test]
    fn responses_stream_rejects_completion_with_unfinished_compaction() {
        let mut mapper = OpenAiResponseEventMapper::new(OPEN_AI_PROVIDER_ID);
        let item: ResponseOutputItem = serde_json::from_value(json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "encrypted-blob"
        }))
        .unwrap();

        let started = mapper.map_event(ResponsesStreamEvent::OutputItemAdded {
            output_index: 0,
            sequence_number: None,
            item,
        });
        assert!(matches!(
            started.as_slice(),
            [Ok(LanguageModelCompletionEvent::Compaction(
                CompactionUpdate::Started
            ))]
        ));

        let mut completed = mapper.map_event(ResponsesStreamEvent::Completed {
            response: ResponseSummary::default(),
        });
        let error = completed.pop().unwrap().unwrap_err();

        assert!(error.to_string().contains("unfinished compaction"));
    }

    #[test]
    fn responses_stream_maps_compaction_output_item() {
        let item: ResponseOutputItem = serde_json::from_value(json!({
            "type": "compaction",
            "id": "cmp_1",
            "encrypted_content": "encrypted-blob"
        }))
        .unwrap();
        let events = vec![
            ResponsesStreamEvent::OutputItemAdded {
                output_index: 0,
                sequence_number: None,
                item: item.clone(),
            },
            ResponsesStreamEvent::OutputItemDone {
                output_index: 0,
                sequence_number: None,
                item,
            },
        ];

        let mapped = map_response_events(events);

        assert_eq!(
            mapped,
            vec![
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::Started),
                LanguageModelCompletionEvent::Compaction(CompactionUpdate::Finished(
                    CompactedContext::ProviderState(
                        provider_compaction_state_from_items(
                            OPEN_AI_PROVIDER_ID,
                            vec![json!({
                                "type": "compaction",
                                "id": "cmp_1",
                                "encrypted_content": "encrypted-blob"
                            })],
                        )
                        .unwrap()
                    )
                )),
            ]
        );
    }

    fn tool_use(id: &str) -> LanguageModelToolUse {
        LanguageModelToolUse {
            id: LanguageModelToolUseId::from(id),
            name: Arc::from("terminal"),
            raw_input: format!(r#"{{"command":"{id}"}}"#),
            input: LanguageModelToolUseInput::Json(json!({ "command": id })),
            is_input_complete: true,
            thought_signature: None,
        }
    }

    fn tool_result(id: &str) -> LanguageModelToolResult {
        LanguageModelToolResult {
            tool_use_id: LanguageModelToolUseId::from(id),
            tool_name: Arc::from("terminal"),
            is_error: false,
            content: vec![LanguageModelToolResultContent::Text(Arc::from("ok"))],
            output: None,
        }
    }

    fn request_message(role: Role, content: Vec<MessageContent>) -> LanguageModelRequestMessage {
        LanguageModelRequestMessage {
            role,
            content,
            cache: false,
            reasoning_details: None,
        }
    }

    /// One line per message, so a test can show the order of the replayed history.
    fn message_shapes(messages: &[crate::RequestMessage]) -> Vec<String> {
        let text = |content: &crate::MessageContent| match content {
            crate::MessageContent::Plain(text) => text.clone(),
            crate::MessageContent::Multipart(parts) => parts
                .iter()
                .map(|part| match part {
                    MessagePart::Text { text } => text.as_str(),
                    MessagePart::Image { .. } => "<image>",
                })
                .collect::<Vec<_>>()
                .join("|"),
        };
        messages
            .iter()
            .map(|message| match message {
                crate::RequestMessage::Assistant {
                    content,
                    tool_calls,
                    reasoning_content,
                    ..
                } => format!(
                    "assistant text={:?} tool_calls={:?} reasoning={:?}",
                    content.as_ref().map(text),
                    tool_calls
                        .iter()
                        .map(|call| call.id.as_str())
                        .collect::<Vec<_>>(),
                    reasoning_content,
                ),
                crate::RequestMessage::Tool { tool_call_id, .. } => format!("tool {tool_call_id}"),
                crate::RequestMessage::User { content } => format!("user {}", text(content)),
                crate::RequestMessage::System { content } => format!("system {}", text(content)),
            })
            .collect()
    }

    fn replay(
        messages: Vec<LanguageModelRequestMessage>,
        interleaved_reasoning: bool,
    ) -> Vec<String> {
        let request = into_open_ai(
            LanguageModelRequest {
                messages,
                ..Default::default()
            },
            "deepseek-flash",
            true,
            false,
            None,
            ChatCompletionMaxTokensParameter::MaxCompletionTokens,
            None,
            interleaved_reasoning,
        )
        .unwrap();
        message_shapes(&request.messages)
    }

    #[test]
    fn into_open_ai_keeps_text_after_a_tool_call_in_the_tool_call_message() {
        // https://github.com/zed-industries/zed/issues/67148
        let shapes = replay(
            vec![
                request_message(
                    Role::Assistant,
                    vec![
                        MessageContent::ToolUse(tool_use("call_a")),
                        MessageContent::Text("Now the copy to /tmp.".into()),
                    ],
                ),
                request_message(
                    Role::User,
                    vec![MessageContent::ToolResult(tool_result("call_a"))],
                ),
            ],
            false,
        );
        assert_eq!(
            shapes,
            vec![
                r#"assistant text=Some("Now the copy to /tmp.") tool_calls=["call_a"] reasoning=None"#,
                "tool call_a",
            ]
        );
    }

    #[test]
    fn into_open_ai_keeps_text_between_tool_calls_in_one_message() {
        let shapes = replay(
            vec![
                request_message(
                    Role::Assistant,
                    vec![
                        MessageContent::Text("before".into()),
                        MessageContent::ToolUse(tool_use("call_a")),
                        MessageContent::Text("between".into()),
                        MessageContent::ToolUse(tool_use("call_b")),
                        MessageContent::Text("after".into()),
                    ],
                ),
                request_message(
                    Role::User,
                    vec![
                        MessageContent::ToolResult(tool_result("call_a")),
                        MessageContent::ToolResult(tool_result("call_b")),
                    ],
                ),
            ],
            false,
        );
        assert_eq!(
            shapes,
            vec![
                r#"assistant text=Some("before|between|after") tool_calls=["call_a", "call_b"] reasoning=None"#,
                "tool call_a",
                "tool call_b",
            ]
        );
    }

    #[test]
    fn into_open_ai_keeps_all_interleaved_reasoning_when_text_follows_a_tool_call() {
        let shapes = replay(
            vec![
                request_message(
                    Role::Assistant,
                    vec![
                        MessageContent::Thinking {
                            text: "plan the call. ".into(),
                            signature: None,
                        },
                        MessageContent::ToolUse(tool_use("call_a")),
                        MessageContent::Thinking {
                            text: "explain the next step.".into(),
                            signature: None,
                        },
                        MessageContent::Text("Now the copy to /tmp.".into()),
                    ],
                ),
                request_message(
                    Role::User,
                    vec![MessageContent::ToolResult(tool_result("call_a"))],
                ),
            ],
            true,
        );
        assert_eq!(
            shapes,
            vec![
                r#"assistant text=Some("Now the copy to /tmp.") tool_calls=["call_a"] reasoning=Some("plan the call. explain the next step.")"#,
                "tool call_a",
            ]
        );
    }
}
