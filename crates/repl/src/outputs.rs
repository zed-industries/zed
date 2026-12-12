//! # REPL Output Module
//!
//! This module provides the core functionality for handling and displaying
//! various types of output from Jupyter kernels.
//!
//! ## Key Components
//!
//! - `OutputContent`: An enum that encapsulates different types of output content.
//! - `ExecutionView`: Manages the display of outputs for a single execution.
//! - `ExecutionStatus`: Represents the current status of an execution.
//!
//! ## Output Types
//!
//! The module supports several output types, including:
//! - Plain text
//! - Markdown
//! - Images (PNG and JPEG)
//! - Tables
//! - Error messages
//!
//! ## Clipboard Support
//!
//! Most output types implement the `SupportsClipboard` trait, allowing
//! users to easily copy output content to the system clipboard.
//!
//! ## Rendering
//!
//! The module provides rendering capabilities for each output type,
//! ensuring proper display within the REPL interface.
//!
//! ## Jupyter Integration
//!
//! This module is designed to work with Jupyter message protocols,
//! interpreting and displaying various types of Jupyter output.

use editor::{Editor, MultiBuffer};
use gpui::{AnyElement, ClipboardItem, Entity, EventEmitter, Render, WeakEntity};
use jupyter_protocol::{ExecutionState, JupyterMessage, JupyterMessageContent, Media, MediaType};
use language::Buffer;
use ui::{CommonAnimationExt, CopyButton, IconButton, Tooltip, prelude::*};

mod image;
use image::ImageView;

mod audio;
use audio::AudioView;

mod markdown;
use markdown::MarkdownView;

mod table;
use table::TableView;

mod json;
use json::JsonView;

mod html;

pub mod plain;
use plain::TerminalOutput;

pub(crate) mod user_error;
use user_error::ErrorView;
use workspace::Workspace;

use crate::repl_settings::ReplSettings;
use settings::Settings;

/// When deciding what to render from a collection of mediatypes, we need to rank them in order of importance
fn rank_mime_type(mimetype: &MediaType) -> usize {
    match mimetype {
        MediaType::DataTable(_) => 8,
        MediaType::Other((mime, _)) if audio::is_audio_mime(mime) => 7,
        MediaType::Html(_) => 6,
        MediaType::Json(_) => 5,
        MediaType::Png(_) => 4,
        MediaType::Jpeg(_) => 3,
        MediaType::Markdown(_) => 2,
        MediaType::Plain(_) => 1,
        // All other media types are not supported in Zed at this time
        _ => 0,
    }
}

pub(crate) trait OutputContent {
    fn clipboard_content(&self, window: &Window, cx: &App) -> Option<ClipboardItem>;
    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        false
    }
    fn buffer_content(&mut self, _window: &mut Window, _cx: &mut App) -> Option<Entity<Buffer>> {
        None
    }
}

impl<V: OutputContent + 'static> OutputContent for Entity<V> {
    fn clipboard_content(&self, window: &Window, cx: &App) -> Option<ClipboardItem> {
        self.read(cx).clipboard_content(window, cx)
    }

    fn has_clipboard_content(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_clipboard_content(window, cx)
    }

    fn has_buffer_content(&self, window: &Window, cx: &App) -> bool {
        self.read(cx).has_buffer_content(window, cx)
    }

    fn buffer_content(&mut self, window: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        self.update(cx, |item, cx| item.buffer_content(window, cx))
    }
}

pub enum Output {
    Plain {
        content: Entity<TerminalOutput>,
        display_id: Option<String>,
    },
    Stream {
        content: Entity<TerminalOutput>,
    },
    Image {
        content: Entity<ImageView>,
        display_id: Option<String>,
    },
    Audio {
        content: Entity<AudioView>,
        display_id: Option<String>,
    },
    ErrorOutput(ErrorView),
    Message(String),
    Table {
        content: Entity<TableView>,
        display_id: Option<String>,
    },
    Markdown {
        content: Entity<MarkdownView>,
        display_id: Option<String>,
    },
    Json {
        content: Entity<JsonView>,
        display_id: Option<String>,
    },
    ClearOutputWaitMarker,
}

impl Output {
    pub fn to_nbformat(&self, cx: &App) -> Option<nbformat::v4::Output> {
        match self {
            Output::Stream { content } => {
                let text = content.read(cx).full_text(cx);
                Some(nbformat::v4::Output::Stream {
                    name: "stdout".to_string(),
                    text: nbformat::v4::MultilineString(text),
                })
            }
            Output::Plain { content, .. } => {
                let text = content.read(cx).full_text(cx);
                let mut data = jupyter_protocol::media::Media::default();
                data.content.push(jupyter_protocol::MediaType::Plain(text));
                Some(nbformat::v4::Output::DisplayData(
                    nbformat::v4::DisplayData {
                        data,
                        metadata: serde_json::Map::new(),
                    },
                ))
            }
            Output::ErrorOutput(error_view) => {
                let traceback_text = error_view.traceback.read(cx).full_text(cx);
                let traceback_lines: Vec<String> =
                    traceback_text.lines().map(|s| s.to_string()).collect();
                Some(nbformat::v4::Output::Error(nbformat::v4::ErrorOutput {
                    ename: error_view.ename.clone(),
                    evalue: error_view.evalue.clone(),
                    traceback: traceback_lines,
                }))
            }
            Output::Image { .. }
            | Output::Audio { .. }
            | Output::Markdown { .. }
            | Output::Table { .. }
            | Output::Json { .. } => None,
            Output::Message(_) => None,
            Output::ClearOutputWaitMarker => None,
        }
    }
}

impl Output {
    fn render_output_controls<V: OutputContent + 'static>(
        v: Entity<V>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<ExecutionView>,
    ) -> Option<AnyElement> {
        if !v.has_clipboard_content(window, cx) && !v.has_buffer_content(window, cx) {
            return None;
        }

        Some(
            h_flex()
                .pl_1()
                .when(v.has_clipboard_content(window, cx), |el| {
                    let v = v.clone();

                    el.child(
                        CopyButton::new(("copy-output", v.entity_id()), "")
                            .tooltip_label("Copy Output")
                            .custom_on_click(move |window, cx| {
                                if let Some(clipboard_item) = v.clipboard_content(window, cx) {
                                    cx.write_to_clipboard(clipboard_item);
                                }
                            }),
                    )
                })
                .when(v.has_buffer_content(window, cx), |el| {
                    let v = v.clone();
                    el.child(
                        IconButton::new(
                            ElementId::Name("open-in-buffer".into()),
                            IconName::FileTextOutlined,
                        )
                        .style(ButtonStyle::Transparent)
                        .tooltip(Tooltip::text("Open in Buffer"))
                        .on_click({
                            let workspace = workspace.clone();
                            move |_, window, cx| {
                                let buffer_content =
                                    v.update(cx, |item, cx| item.buffer_content(window, cx));

                                if let Some(buffer_content) = buffer_content.as_ref() {
                                    let buffer = buffer_content.clone();
                                    let editor = Box::new(cx.new(|cx| {
                                        let multibuffer = cx.new(|cx| {
                                            let mut multi_buffer =
                                                MultiBuffer::singleton(buffer.clone(), cx);

                                            multi_buffer.set_title("REPL Output".to_string(), cx);
                                            multi_buffer
                                        });

                                        Editor::for_multibuffer(multibuffer, None, window, cx)
                                    }));
                                    workspace
                                        .update(cx, |workspace, cx| {
                                            workspace.add_item_to_active_pane(
                                                editor, None, true, window, cx,
                                            );
                                        })
                                        .ok();
                                }
                            }
                        }),
                    )
                })
                .into_any_element(),
        )
    }

    pub fn content(&self, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
        match self {
            Self::Plain { content, .. } => Some(content.clone().into_any_element()),
            Self::Markdown { content, .. } => Some(content.clone().into_any_element()),
            Self::Stream { content, .. } => Some(content.clone().into_any_element()),
            Self::Image { content, .. } => Some(content.clone().into_any_element()),
            Self::Audio { content, .. } => Some(content.clone().into_any_element()),
            Self::Message(message) => Some(div().child(message.clone()).into_any_element()),
            Self::Table { content, .. } => Some(content.clone().into_any_element()),
            Self::Json { content, .. } => Some(content.clone().into_any_element()),
            Self::ErrorOutput(error_view) => error_view.render(window, cx),
            Self::ClearOutputWaitMarker => None,
        }
    }

    pub fn render(
        &self,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<ExecutionView>,
    ) -> impl IntoElement + use<> {
        let max_width =
            plain::max_width_for_columns(ReplSettings::get_global(cx).max_columns, window, cx);
        let content = self.content(window, cx);

        let needs_horizontal_scroll = matches!(self, Self::Table { .. });

        h_flex()
            .id("output-content")
            .w_full()
            .when_else(
                needs_horizontal_scroll,
                |this| this.overflow_x_scroll(),
                |this| this.overflow_x_hidden(),
            )
            .items_start()
            .child(
                div()
                    .when(!needs_horizontal_scroll, |el| {
                        el.flex_1().w_full().overflow_x_hidden()
                    })
                    .when_some(max_width, |el, max_width| el.max_w(max_width))
                    .children(content),
            )
            .children(match self {
                Self::Plain { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::Markdown { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::Stream { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::Image { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::Audio { .. } => None,
                Self::Json { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::ErrorOutput(err) => Some(
                    h_flex()
                        .pl_1()
                        .child({
                            let ename = err.ename.clone();
                            let evalue = err.evalue.clone();
                            let traceback = err.traceback.clone();
                            let traceback_text = traceback.read(cx).full_text(cx);
                            let full_error = format!("{}: {}\n{}", ename, evalue, traceback_text);

                            CopyButton::new("copy-full-error", full_error)
                                .tooltip_label("Copy Full Error")
                        })
                        .child(
                            IconButton::new(
                                ElementId::Name("open-full-error-in-buffer-traceback".into()),
                                IconName::FileTextOutlined,
                            )
                            .style(ButtonStyle::Transparent)
                            .tooltip(Tooltip::text("Open Full Error in Buffer"))
                            .on_click({
                                let ename = err.ename.clone();
                                let evalue = err.evalue.clone();
                                let traceback = err.traceback.clone();
                                move |_, window, cx| {
                                    if let Some(workspace) = workspace.upgrade() {
                                        let traceback_text = traceback.read(cx).full_text(cx);
                                        let full_error =
                                            format!("{}: {}\n{}", ename, evalue, traceback_text);
                                        let buffer = cx.new(|cx| {
                                            let mut buffer = Buffer::local(full_error, cx)
                                                .with_language(language::PLAIN_TEXT.clone(), cx);
                                            buffer
                                                .set_capability(language::Capability::ReadOnly, cx);
                                            buffer
                                        });
                                        let editor = Box::new(cx.new(|cx| {
                                            let multibuffer = cx.new(|cx| {
                                                let mut multi_buffer =
                                                    MultiBuffer::singleton(buffer.clone(), cx);
                                                multi_buffer
                                                    .set_title("Full Error".to_string(), cx);
                                                multi_buffer
                                            });
                                            Editor::for_multibuffer(multibuffer, None, window, cx)
                                        }));
                                        workspace.update(cx, |workspace, cx| {
                                            workspace.add_item_to_active_pane(
                                                editor, None, true, window, cx,
                                            );
                                        });
                                    }
                                }
                            }),
                        )
                        .into_any_element(),
                ),
                Self::Message(_) => None,
                Self::Table { content, .. } => {
                    Self::render_output_controls(content.clone(), workspace, window, cx)
                }
                Self::ClearOutputWaitMarker => None,
            })
    }

    pub fn display_id(&self) -> Option<String> {
        match self {
            Output::Plain { display_id, .. } => display_id.clone(),
            Output::Stream { .. } => None,
            Output::Image { display_id, .. } => display_id.clone(),
            Output::Audio { display_id, .. } => display_id.clone(),
            Output::ErrorOutput(_) => None,
            Output::Message(_) => None,
            Output::Table { display_id, .. } => display_id.clone(),
            Output::Markdown { display_id, .. } => display_id.clone(),
            Output::Json { display_id, .. } => display_id.clone(),
            Output::ClearOutputWaitMarker => None,
        }
    }

    pub fn new(
        data: &Media,
        display_id: Option<String>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        match data.richest(rank_mime_type) {
            Some(MediaType::Json(json_value)) => match JsonView::from_value(json_value.clone()) {
                Ok(json_view) => Output::Json {
                    content: cx.new(|_| json_view),
                    display_id,
                },
                Err(_) => Output::Message("Failed to parse JSON".to_string()),
            },
            Some(MediaType::Plain(text)) => Output::Plain {
                content: cx.new(|cx| TerminalOutput::from(text, window, cx)),
                display_id,
            },
            Some(MediaType::Markdown(text)) => {
                let content = cx.new(|cx| MarkdownView::from(text.clone(), cx));
                Output::Markdown {
                    content,
                    display_id,
                }
            }
            Some(MediaType::Png(data)) | Some(MediaType::Jpeg(data)) => match ImageView::from(data)
            {
                Ok(view) => Output::Image {
                    content: cx.new(|_| view),
                    display_id,
                },
                Err(error) => Output::Message(format!("Failed to load image: {}", error)),
            },
            Some(MediaType::DataTable(data)) => Output::Table {
                content: cx.new(|cx| TableView::new(data, window, cx)),
                display_id,
            },
            Some(MediaType::Html(html_content)) => {
                match audio::extract_audio_from_html(html_content) {
                    audio::HtmlAudio::Decoded(data) => Output::Audio {
                        content: cx.new(|cx| AudioView::new(data, cx)),
                        display_id,
                    },
                    audio::HtmlAudio::Unplayable(reason) => Output::Audio {
                        content: cx.new(|_| AudioView::unsupported(&reason)),
                        display_id,
                    },
                    audio::HtmlAudio::NotAudio => match html::html_to_markdown(html_content) {
                        Ok(markdown_text) => {
                            let content = cx.new(|cx| MarkdownView::from(markdown_text, cx));
                            Output::Markdown {
                                content,
                                display_id,
                            }
                        }
                        Err(_) => Output::Plain {
                            content: cx.new(|cx| TerminalOutput::from(html_content, window, cx)),
                            display_id,
                        },
                    },
                }
            }
            Some(MediaType::Other((mime, value))) if audio::is_audio_mime(&mime) => {
                match value.as_str().map(audio::decode_audio_base64) {
                    Some(Ok(data)) => Output::Audio {
                        content: cx.new(|cx| AudioView::new(data, cx)),
                        display_id,
                    },
                    Some(Err(error)) => {
                        Output::Message(format!("Failed to decode audio: {}", error))
                    }
                    None => Output::Message("Failed to decode audio".to_string()),
                }
            }
            // Any other media types are not supported
            _ => Output::Message("Unsupported media type".to_string()),
        }
    }
}

#[derive(Default, Clone, Debug)]
pub enum ExecutionStatus {
    #[default]
    Unknown,
    ConnectingToKernel,
    Queued,
    Executing,
    Finished,
    ShuttingDown,
    Shutdown,
    KernelErrored(String),
    Restarting,
}

pub struct ExecutionViewFinishedEmpty;
pub struct ExecutionViewFinishedSmall(pub String);

pub struct InputReplyEvent {
    pub value: String,
    pub parent_message: JupyterMessage,
}

struct PendingInput {
    prompt: String,
    password: bool,
    editor: Entity<Editor>,
    parent_message: JupyterMessage,
}

/// An ExecutionView shows the outputs of an execution.
/// It can hold zero or more outputs, which the user
/// sees as "the output" for a single execution.
pub struct ExecutionView {
    workspace: WeakEntity<Workspace>,
    pub outputs: Vec<Output>,
    pub status: ExecutionStatus,
    pending_input: Option<PendingInput>,
}

impl EventEmitter<ExecutionViewFinishedEmpty> for ExecutionView {}
impl EventEmitter<ExecutionViewFinishedSmall> for ExecutionView {}
impl EventEmitter<InputReplyEvent> for ExecutionView {}

impl ExecutionView {
    pub fn new(
        status: ExecutionStatus,
        workspace: WeakEntity<Workspace>,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            workspace,
            outputs: Default::default(),
            status,
            pending_input: None,
        }
    }

    fn submit_input(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending_input) = self.pending_input.take() {
            let value = pending_input.editor.read(cx).text(cx);

            let display_text = if pending_input.password {
                format!("{}{}", pending_input.prompt, "*".repeat(value.len()))
            } else {
                format!("{}{}", pending_input.prompt, value)
            };
            self.outputs.push(Output::Message(display_text));

            cx.emit(InputReplyEvent {
                value,
                parent_message: pending_input.parent_message,
            });
            cx.notify();
        }
    }

    /// Handle an InputRequest message, storing the full message for replying
    pub fn handle_input_request(
        &mut self,
        message: &JupyterMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let JupyterMessageContent::InputRequest(input_request) = &message.content {
            let prompt = input_request.prompt.clone();
            let password = input_request.password;

            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Type here and press Enter", window, cx);
                if password {
                    editor.set_masked(true, cx);
                }
                editor
            });

            self.pending_input = Some(PendingInput {
                prompt,
                password,
                editor,
                parent_message: message.clone(),
            });
            cx.notify();
        }
    }

    /// Accept a Jupyter message belonging to this execution
    pub fn push_message(
        &mut self,
        message: &JupyterMessageContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let output: Output = match message {
            JupyterMessageContent::ExecuteResult(result) => Output::new(
                &result.data,
                result.transient.as_ref().and_then(|t| t.display_id.clone()),
                window,
                cx,
            ),
            JupyterMessageContent::DisplayData(result) => Output::new(
                &result.data,
                result.transient.as_ref().and_then(|t| t.display_id.clone()),
                window,
                cx,
            ),
            JupyterMessageContent::StreamContent(result) => {
                // Previous stream data will combine together, handling colors, carriage returns, etc
                if let Some(new_terminal) = self.apply_terminal_text(&result.text, window, cx) {
                    new_terminal
                } else {
                    return;
                }
            }
            JupyterMessageContent::ErrorOutput(result) => {
                let terminal =
                    cx.new(|cx| TerminalOutput::from(&result.traceback.join("\n"), window, cx));

                Output::ErrorOutput(ErrorView {
                    ename: result.ename.clone(),
                    evalue: result.evalue.clone(),
                    traceback: terminal,
                })
            }
            JupyterMessageContent::ExecuteReply(reply) => {
                for payload in reply.payload.iter() {
                    if let jupyter_protocol::Payload::Page { data, .. } = payload {
                        let output = Output::new(data, None, window, cx);
                        self.outputs.push(output);
                    }
                }
                cx.notify();
                return;
            }
            JupyterMessageContent::ClearOutput(options) => {
                if !options.wait {
                    self.outputs.clear();
                    cx.notify();
                    return;
                }

                // Create a marker to clear the output after we get in a new output
                Output::ClearOutputWaitMarker
            }
            JupyterMessageContent::InputRequest(_) => {
                // InputRequest is handled by handle_input_request which needs the full message
                return;
            }
            JupyterMessageContent::Status(status) => {
                match status.execution_state {
                    ExecutionState::Busy => {
                        self.status = ExecutionStatus::Executing;
                    }
                    ExecutionState::Idle => {
                        self.status = ExecutionStatus::Finished;
                        self.pending_input = None;
                        if self.outputs.is_empty() {
                            cx.emit(ExecutionViewFinishedEmpty);
                        } else if ReplSettings::get_global(cx).inline_output {
                            if let Some(small_text) = self.get_small_inline_output(cx) {
                                cx.emit(ExecutionViewFinishedSmall(small_text));
                            }
                        }
                    }
                    ExecutionState::Unknown => self.status = ExecutionStatus::Unknown,
                    ExecutionState::Starting => self.status = ExecutionStatus::ConnectingToKernel,
                    ExecutionState::Restarting => self.status = ExecutionStatus::Restarting,
                    ExecutionState::Terminating => self.status = ExecutionStatus::ShuttingDown,
                    ExecutionState::AutoRestarting => self.status = ExecutionStatus::Restarting,
                    ExecutionState::Dead => self.status = ExecutionStatus::Shutdown,
                    ExecutionState::Other(_) => self.status = ExecutionStatus::Unknown,
                }
                cx.notify();
                return;
            }
            _msg => {
                return;
            }
        };

        // Check for a clear output marker as the previous output, so we can clear it out
        if let Some(output) = self.outputs.last()
            && let Output::ClearOutputWaitMarker = output
        {
            self.outputs.clear();
        }

        self.outputs.push(output);

        cx.notify();
    }

    pub fn update_display_data(
        &mut self,
        data: &Media,
        display_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut any = false;

        self.outputs.iter_mut().for_each(|output| {
            if let Some(other_display_id) = output.display_id().as_ref()
                && other_display_id == display_id
            {
                *output = Output::new(data, Some(display_id.to_owned()), window, cx);
                any = true;
            }
        });

        if any {
            cx.notify();
        }
    }

    /// Check if the output is a single small plain text that can be shown inline.
    /// Returns the text if it's suitable for inline display (single line, short enough).
    fn get_small_inline_output(&self, cx: &App) -> Option<String> {
        // Only consider single outputs
        if self.outputs.len() != 1 {
            return None;
        }

        let output = self.outputs.first()?;

        // Only Plain outputs can be inlined
        let content = match output {
            Output::Plain { content, .. } => content,
            _ => return None,
        };

        let text = content.read(cx).full_text(cx);
        let trimmed = text.trim();

        let max_length = ReplSettings::get_global(cx).inline_output_max_length;

        // Must be a single line and within the configured max length
        if trimmed.contains('\n') || trimmed.len() > max_length {
            return None;
        }

        Some(trimmed.to_string())
    }

    fn apply_terminal_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Output> {
        if let Some(last_output) = self.outputs.last_mut()
            && let Output::Stream {
                content: last_stream,
            } = last_output
        {
            // Don't need to add a new output, we already have a terminal output
            // and can just update the most recent terminal output
            last_stream.update(cx, |last_stream, cx| {
                last_stream.append_text(text, cx);
                cx.notify();
            });
            return None;
        }

        Some(Output::Stream {
            content: cx.new(|cx| TerminalOutput::from(text, window, cx)),
        })
    }
}

impl ExecutionView {
    #[cfg(test)]
    fn output_as_stream_text(&self, cx: &App) -> Option<String> {
        self.outputs.iter().find_map(|output| {
            if let Output::Stream { content } = output {
                Some(content.read(cx).full_text(cx))
            } else {
                None
            }
        })
    }
}

impl Render for ExecutionView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let status = match &self.status {
            ExecutionStatus::ConnectingToKernel => Label::new("Connecting to kernel...")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::Executing => h_flex()
                .gap_2()
                .child(
                    Icon::new(IconName::ArrowCircle)
                        .size(IconSize::Small)
                        .color(Color::Muted)
                        .with_rotate_animation(3),
                )
                .child(Label::new("Executing...").color(Color::Muted))
                .into_any_element(),
            ExecutionStatus::Finished => Icon::new(IconName::Check)
                .size(IconSize::Small)
                .into_any_element(),
            ExecutionStatus::Unknown => Label::new("Unknown status")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::ShuttingDown => Label::new("Kernel shutting down...")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::Restarting => Label::new("Kernel restarting...")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::Shutdown => Label::new("Kernel shutdown")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::Queued => Label::new("Queued...")
                .color(Color::Muted)
                .into_any_element(),
            ExecutionStatus::KernelErrored(error) => Label::new(format!("Kernel error: {}", error))
                .color(Color::Error)
                .into_any_element(),
        };

        let pending_input_element = self.pending_input.as_ref().map(|pending_input| {
            let prompt_label = if pending_input.prompt.is_empty() {
                "Input:".to_string()
            } else {
                pending_input.prompt.clone()
            };

            div()
                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                    this.submit_input(window, cx);
                }))
                .w_full()
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new(prompt_label).color(Color::Muted))
                        .child(
                            div()
                                .px_2()
                                .py_1()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .rounded_md()
                                .child(pending_input.editor.clone()),
                        ),
                )
        });

        if self.outputs.is_empty() && pending_input_element.is_none() {
            return v_flex()
                .min_h(window.line_height())
                .justify_center()
                .child(status)
                .into_any_element();
        }

        div()
            .w_full()
            .children(
                self.outputs
                    .iter()
                    .map(|output| output.render(self.workspace.clone(), window, cx)),
            )
            .children(pending_input_element)
            .children(match self.status {
                ExecutionStatus::Executing => vec![status],
                ExecutionStatus::Queued => vec![status],
                _ => vec![],
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use gpui::TestAppContext;
    use jupyter_protocol::{
        ClearOutput, ErrorOutput, ExecutionState, InputRequest, JupyterMessage,
        JupyterMessageContent, MediaType, Status, Stdio, StreamContent,
    };
    use settings::SettingsStore;
    use std::path::Path;
    use std::sync::Arc;

    #[test]
    fn test_rank_mime_type_ordering() {
        let data_table = MediaType::DataTable(Box::default());
        let audio = MediaType::Other(("audio/wav".to_string(), serde_json::json!("")));
        let html = MediaType::Html(String::new());
        let json = MediaType::Json(serde_json::json!({}));
        let png = MediaType::Png(String::new());
        let jpeg = MediaType::Jpeg(String::new());
        let markdown = MediaType::Markdown(String::new());
        let plain = MediaType::Plain(String::new());

        assert_eq!(rank_mime_type(&data_table), 8);
        assert_eq!(rank_mime_type(&audio), 7);
        assert_eq!(rank_mime_type(&html), 6);
        assert_eq!(rank_mime_type(&json), 5);
        assert_eq!(rank_mime_type(&png), 4);
        assert_eq!(rank_mime_type(&jpeg), 3);
        assert_eq!(rank_mime_type(&markdown), 2);
        assert_eq!(rank_mime_type(&plain), 1);

        assert!(rank_mime_type(&data_table) > rank_mime_type(&audio));
        assert!(rank_mime_type(&audio) > rank_mime_type(&html));
        assert!(rank_mime_type(&html) > rank_mime_type(&json));
        assert!(rank_mime_type(&json) > rank_mime_type(&png));
        assert!(rank_mime_type(&png) > rank_mime_type(&jpeg));
        assert!(rank_mime_type(&jpeg) > rank_mime_type(&markdown));
        assert!(rank_mime_type(&markdown) > rank_mime_type(&plain));
    }

    #[test]
    fn test_rank_mime_type_unsupported_returns_zero() {
        let svg = MediaType::Svg(String::new());
        let latex = MediaType::Latex(String::new());
        let video = MediaType::Other(("video/mp4".to_string(), serde_json::json!("")));

        assert_eq!(rank_mime_type(&svg), 0);
        assert_eq!(rank_mime_type(&latex), 0);
        assert_eq!(rank_mime_type(&video), 0);
    }

    #[gpui::test]
    async fn test_output_new_audio_html(cx: &mut TestAppContext) {
        let (mut cx, _workspace) = init_test(cx).await;
        let payload = base64::engine::general_purpose::STANDARD.encode(b"fake-wav-bytes");
        let html = format!(
            r#"<audio controls="controls"><source src="data:audio/wav;base64,{payload}" type="audio/wav"/></audio>"#
        );
        let media = Media::new(vec![MediaType::Html(html)]);

        cx.update(|window, cx| {
            let output = Output::new(&media, None, window, cx);
            assert!(
                matches!(output, Output::Audio { .. }),
                "audio html should produce an audio output"
            );
        });
    }

    #[gpui::test]
    async fn test_output_new_audio_mime_type(cx: &mut TestAppContext) {
        let (mut cx, _workspace) = init_test(cx).await;
        let payload = base64::engine::general_purpose::STANDARD.encode(b"fake-wav-bytes");
        let media = Media::new(vec![MediaType::Other((
            "audio/wav".to_string(),
            serde_json::json!(payload),
        ))]);

        cx.update(|window, cx| {
            let output = Output::new(&media, None, window, cx);
            assert!(
                matches!(output, Output::Audio { .. }),
                "raw audio mime should produce an audio output"
            );
        });
    }

    #[gpui::test]
    async fn test_output_new_plain_html_stays_markdown(cx: &mut TestAppContext) {
        let (mut cx, _workspace) = init_test(cx).await;
        let media = Media::new(vec![MediaType::Html("<h1>Hello</h1>".to_string())]);

        cx.update(|window, cx| {
            let output = Output::new(&media, None, window, cx);
            assert!(
                matches!(output, Output::Markdown { .. }),
                "non-audio html should keep the existing markdown path"
            );
        });
    }

    async fn init_test(
        cx: &mut TestAppContext,
    ) -> (gpui::VisualTestContext, WeakEntity<workspace::Workspace>) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
        let fs = project::FakeFs::new(cx.background_executor.clone());
        let project = project::Project::test(fs, [] as [&Path; 0], cx).await;
        let window =
            cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project, window, cx));
        let workspace = window
            .read_with(cx, |mw, _| mw.workspace().clone())
            .unwrap();
        let weak_workspace = workspace.downgrade();
        let visual_cx = gpui::VisualTestContext::from_window(window.into(), cx);
        (visual_cx, weak_workspace)
    }

    fn create_execution_view(
        cx: &mut gpui::VisualTestContext,
        weak_workspace: WeakEntity<workspace::Workspace>,
    ) -> Entity<ExecutionView> {
        cx.update(|_window, cx| {
            cx.new(|cx| ExecutionView::new(ExecutionStatus::Queued, weak_workspace, cx))
        })
    }

    #[gpui::test]
    async fn test_push_message_stream_content(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "hello world\n".to_string(),
                });
                view.push_message(&message, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert_eq!(view.outputs.len(), 1);
            assert!(matches!(view.outputs[0], Output::Stream { .. }));
            let text = view.output_as_stream_text(cx);
            assert!(text.is_some());
            assert!(text.as_ref().is_some_and(|t| t.contains("hello world")));
        });
    }

    #[gpui::test]
    async fn test_push_message_stream_appends(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message1 = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "first ".to_string(),
                });
                let message2 = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "second".to_string(),
                });
                view.push_message(&message1, window, cx);
                view.push_message(&message2, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert_eq!(
                view.outputs.len(),
                1,
                "consecutive streams should merge into one output"
            );
            let text = view.output_as_stream_text(cx);
            assert!(text.as_ref().is_some_and(|t| t.contains("first ")));
            assert!(text.as_ref().is_some_and(|t| t.contains("second")));
        });
    }

    #[gpui::test]
    async fn test_push_message_error_output(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message = JupyterMessageContent::ErrorOutput(ErrorOutput {
                    ename: "NameError".to_string(),
                    evalue: "name 'x' is not defined".to_string(),
                    traceback: vec![
                        "Traceback (most recent call last):".to_string(),
                        "NameError: name 'x' is not defined".to_string(),
                    ],
                });
                view.push_message(&message, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert_eq!(view.outputs.len(), 1);
            match &view.outputs[0] {
                Output::ErrorOutput(error_view) => {
                    assert_eq!(error_view.ename, "NameError");
                    assert_eq!(error_view.evalue, "name 'x' is not defined");
                }
                other => panic!(
                    "expected ErrorOutput, got {:?}",
                    std::mem::discriminant(other)
                ),
            }
        });
    }

    #[gpui::test]
    async fn test_push_message_clear_output_immediate(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let stream = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "some output\n".to_string(),
                });
                view.push_message(&stream, window, cx);
                assert_eq!(view.outputs.len(), 1);

                let clear = JupyterMessageContent::ClearOutput(ClearOutput { wait: false });
                view.push_message(&clear, window, cx);
                assert_eq!(
                    view.outputs.len(),
                    0,
                    "immediate clear should remove all outputs"
                );
            });
        });
    }

    #[gpui::test]
    async fn test_push_message_clear_output_deferred(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let stream = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "old output\n".to_string(),
                });
                view.push_message(&stream, window, cx);
                assert_eq!(view.outputs.len(), 1);

                let clear = JupyterMessageContent::ClearOutput(ClearOutput { wait: true });
                view.push_message(&clear, window, cx);
                assert_eq!(view.outputs.len(), 2, "deferred clear adds a wait marker");
                assert!(matches!(view.outputs[1], Output::ClearOutputWaitMarker));

                let new_stream = JupyterMessageContent::StreamContent(StreamContent {
                    name: Stdio::Stdout,
                    text: "new output\n".to_string(),
                });
                view.push_message(&new_stream, window, cx);
                assert_eq!(
                    view.outputs.len(),
                    1,
                    "next output after wait marker should clear previous outputs"
                );
            });
        });
    }

    #[gpui::test]
    async fn test_push_message_status_transitions(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let busy = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Busy,
                });
                view.push_message(&busy, window, cx);
                assert!(matches!(view.status, ExecutionStatus::Executing));

                let idle = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Idle,
                });
                view.push_message(&idle, window, cx);
                assert!(matches!(view.status, ExecutionStatus::Finished));

                let starting = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Starting,
                });
                view.push_message(&starting, window, cx);
                assert!(matches!(view.status, ExecutionStatus::ConnectingToKernel));

                let dead = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Dead,
                });
                view.push_message(&dead, window, cx);
                assert!(matches!(view.status, ExecutionStatus::Shutdown));

                let restarting = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Restarting,
                });
                view.push_message(&restarting, window, cx);
                assert!(matches!(view.status, ExecutionStatus::Restarting));

                let terminating = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Terminating,
                });
                view.push_message(&terminating, window, cx);
                assert!(matches!(view.status, ExecutionStatus::ShuttingDown));
            });
        });
    }

    #[gpui::test]
    async fn test_push_message_status_idle_emits_finished_empty(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        let emitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let emitted_clone = emitted.clone();

        cx.update(|_, cx| {
            cx.subscribe(
                &execution_view,
                move |_, _event: &ExecutionViewFinishedEmpty, _cx| {
                    emitted_clone.store(true, std::sync::atomic::Ordering::SeqCst);
                },
            )
            .detach();
        });

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                assert!(view.outputs.is_empty());
                let idle = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Idle,
                });
                view.push_message(&idle, window, cx);
            });
        });

        assert!(
            emitted.load(std::sync::atomic::Ordering::SeqCst),
            "should emit ExecutionViewFinishedEmpty when idle with no outputs"
        );
    }

    #[gpui::test]
    async fn test_handle_input_request_creates_pending_input(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                assert!(view.pending_input.is_none());

                let message = JupyterMessage::new(
                    InputRequest {
                        prompt: "Enter name: ".to_string(),
                        password: false,
                    },
                    None,
                );
                view.handle_input_request(&message, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert!(view.pending_input.is_some());
            let pending = view.pending_input.as_ref().unwrap();
            assert_eq!(pending.prompt, "Enter name: ");
            assert!(!pending.password);
        });
    }

    #[gpui::test]
    async fn test_handle_input_request_with_password(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message = JupyterMessage::new(
                    InputRequest {
                        prompt: "Password: ".to_string(),
                        password: true,
                    },
                    None,
                );
                view.handle_input_request(&message, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert!(view.pending_input.is_some());
            let pending = view.pending_input.as_ref().unwrap();
            assert_eq!(pending.prompt, "Password: ");
            assert!(pending.password);
        });
    }

    #[gpui::test]
    async fn test_submit_input_emits_reply_event(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        let received_value = Arc::new(std::sync::Mutex::new(None::<String>));
        let received_clone = received_value.clone();

        cx.update(|_, cx| {
            cx.subscribe(&execution_view, move |_, event: &InputReplyEvent, _cx| {
                *received_clone.lock().unwrap() = Some(event.value.clone());
            })
            .detach();
        });

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message = JupyterMessage::new(
                    InputRequest {
                        prompt: "Name: ".to_string(),
                        password: false,
                    },
                    None,
                );
                view.handle_input_request(&message, window, cx);

                // Type into the editor
                if let Some(ref pending) = view.pending_input {
                    pending.editor.update(cx, |editor, cx| {
                        editor.set_text("test_user", window, cx);
                    });
                }

                view.submit_input(window, cx);
            });
        });

        let value = received_value.lock().unwrap().clone();
        assert_eq!(value, Some("test_user".to_string()));

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert!(
                view.pending_input.is_none(),
                "pending_input should be cleared after submit"
            );
        });
    }

    #[gpui::test]
    async fn test_status_idle_clears_pending_input(cx: &mut TestAppContext) {
        let (mut cx, workspace) = init_test(cx).await;
        let execution_view = create_execution_view(&mut cx, workspace);

        cx.update(|window, cx| {
            execution_view.update(cx, |view, cx| {
                let message = JupyterMessage::new(
                    InputRequest {
                        prompt: "Input: ".to_string(),
                        password: false,
                    },
                    None,
                );
                view.handle_input_request(&message, window, cx);
                assert!(view.pending_input.is_some());

                // Simulate kernel going idle (e.g., execution interrupted)
                let idle = JupyterMessageContent::Status(Status {
                    execution_state: ExecutionState::Idle,
                });
                view.push_message(&idle, window, cx);
            });
        });

        cx.update(|_, cx| {
            let view = execution_view.read(cx);
            assert!(
                view.pending_input.is_none(),
                "pending_input should be cleared when kernel goes idle"
            );
        });
    }
}
