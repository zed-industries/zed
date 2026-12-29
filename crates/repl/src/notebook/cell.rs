use std::sync::Arc;
use std::time::{Duration, Instant};

use editor::{Editor, EditorMode, MultiBuffer, SizingBehavior};
use futures::{StreamExt as _, future::Shared};
use gpui::{
    App, Entity, EventEmitter, Focusable, Hsla, InteractiveElement, RetainAllImageCache,
    StatefulInteractiveElement, Task, prelude::*,
};
use jupyter_protocol::{
    JupyterMessage, JupyterMessageContent, Stdio, Transient, UpdateDisplayData,
};
use language::{Buffer, Language, LanguageRegistry};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use nbformat::v4::{CellId, CellMetadata, CellType};
use settings::Settings as _;
use ui::{CommonAnimationExt, IconButtonShape, prelude::*};
use util::ResultExt;
use zed_actions::notebook::InterruptKernel;

use crate::{
    notebook::{CODE_BLOCK_INSET, GUTTER_WIDTH},
    outputs::{Output, plain, plain::TerminalOutput, user_error::ErrorView},
    repl_settings::ReplSettings,
};

#[derive(Copy, Clone, PartialEq, PartialOrd)]
pub enum CellPosition {
    First,
    Middle,
    Last,
}

pub enum CellControlType {
    RunCell,
    RerunCell,
    StopCell,
    ClearCell,
    CellOptions,
    CollapseCell,
    ExpandCell,
}

pub enum CellEvent {
    Run(CellId),
    FocusedIn(CellId),
}

pub enum MarkdownCellEvent {
    FinishedEditing,
    Run(CellId),
}

impl CellControlType {
    fn icon_name(&self) -> IconName {
        match self {
            CellControlType::RunCell => IconName::PlayFilled,
            CellControlType::RerunCell => IconName::ArrowCircle,
            CellControlType::StopCell => IconName::Stop,
            CellControlType::ClearCell => IconName::ListX,
            CellControlType::CellOptions => IconName::Ellipsis,
            CellControlType::CollapseCell => IconName::ChevronDown,
            CellControlType::ExpandCell => IconName::ChevronRight,
        }
    }
    fn id(&self) -> &'static str {
        match self {
            CellControlType::RunCell => "CellControlType::RunCell",
            CellControlType::RerunCell => "CellControlType::RerunCell",
            CellControlType::StopCell => "CellControlType::StopCell",
            CellControlType::ClearCell => "CellControlType::ClearCell",
            CellControlType::CellOptions => "CellControlType::CellOptions",
            CellControlType::CollapseCell => "CellControlType::CollapseCelln",
            CellControlType::ExpandCell => "CellControlType::ExpandCell",
        }
    }
}

pub struct CellControl {
    button: IconButton,
}

impl CellControl {
    fn new(id: impl Into<SharedString>, control_type: CellControlType) -> Self {
        let icon_name = control_type.icon_name();
        let id = id.into();
        let button = IconButton::new(id, icon_name)
            .icon_size(IconSize::Small)
            .shape(IconButtonShape::Square);
        Self { button }
    }
}

impl Clickable for CellControl {
    fn on_click(
        self,
        handler: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let button = self.button.on_click(handler);
        Self { button }
    }

    fn cursor_style(self, _cursor_style: gpui::CursorStyle) -> Self {
        self
    }
}

/// A notebook cell
#[derive(Clone)]
pub enum Cell {
    Code(Entity<CodeCell>),
    Markdown(Entity<MarkdownCell>),
    Raw(Entity<RawCell>),
}

pub(crate) enum MovementDirection {
    Start,
    End,
}

/// A rendered output paired with the notebook representation it was built from.
///
/// [`Output`] renders only the richest mime type in a bundle and drops the rest,
/// and images, tables and HTML have no path back to nbformat at all, so saving
/// has to write this retained copy rather than re-derive one from what is on
/// screen. Keeping the two together means an output cannot be rendered without
/// also being saveable.
pub(super) struct CellOutput {
    view: Output,
    serialized: nbformat::v4::Output,
    /// The kernel's `transient.display_id`, which later `update_display_data`
    /// messages target, with the session of the kernel that sent it. Transient
    /// data belongs to the live session and is never written to the notebook.
    display: Option<DisplayKey>,
}

/// A display ID only means something within the kernel session that issued it,
/// and the Jupyter protocol gives a restarted kernel a new session ID.
#[derive(PartialEq)]
struct DisplayKey {
    session: String,
    display_id: String,
}

impl CellOutput {
    fn from_nbformat(output: nbformat::v4::Output, window: &mut Window, cx: &mut App) -> Self {
        let view = match &output {
            nbformat::v4::Output::Stream { text, .. } => Output::Stream {
                content: cx.new(|cx| TerminalOutput::from(&text.0, window, cx)),
            },
            nbformat::v4::Output::DisplayData(display_data) => {
                Output::new(&display_data.data, None, window, cx)
            }
            nbformat::v4::Output::ExecuteResult(execute_result) => {
                Output::new(&execute_result.data, None, window, cx)
            }
            nbformat::v4::Output::Error(error) => Output::ErrorOutput(ErrorView {
                ename: error.ename.clone(),
                evalue: error.evalue.clone(),
                traceback: cx
                    .new(|cx| TerminalOutput::from(&error.traceback.join("\n"), window, cx)),
            }),
        };

        Self {
            view,
            serialized: output,
            display: None,
        }
    }

    fn with_display_id(mut self, transient: Option<&Transient>, session: &str) -> Self {
        self.display = transient
            .and_then(|transient| transient.display_id.clone())
            .map(|display_id| DisplayKey {
                session: session.to_string(),
                display_id,
            });
        self
    }

    /// Replaces the data and metadata of a `display_data` or `execute_result`,
    /// keeping its output type and execution count.
    fn update(&mut self, update: &UpdateDisplayData, window: &mut Window, cx: &mut App) {
        match &mut self.serialized {
            nbformat::v4::Output::DisplayData(display_data) => {
                display_data.data = update.data.clone();
                display_data.metadata = update.metadata.clone();
            }
            nbformat::v4::Output::ExecuteResult(execute_result) => {
                execute_result.data = update.data.clone();
                execute_result.metadata = update.metadata.clone();
            }
            nbformat::v4::Output::Stream { .. } | nbformat::v4::Output::Error(_) => return,
        }
        let display_id = self.display.as_ref().map(|key| key.display_id.clone());
        self.view = Output::new(&update.data, display_id, window, cx);
    }
}

/// Splits cell source the way the notebook format stores it: one entry per line,
/// each keeping its trailing newline, with no newline added to the last line.
/// Appending one unconditionally rewrites every cell the first time a notebook is
/// saved.
fn split_source_lines(source: &str) -> Vec<String> {
    source
        .split_inclusive('\n')
        .map(|line| line.to_string())
        .collect()
}

fn convert_outputs(
    outputs: &Vec<nbformat::v4::Output>,
    window: &mut Window,
    cx: &mut App,
) -> Vec<CellOutput> {
    outputs
        .iter()
        .map(|output| CellOutput::from_nbformat(output.clone(), window, cx))
        .collect()
}

impl Cell {
    pub fn id(&self, cx: &App) -> CellId {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).id().clone(),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).id().clone(),
            Cell::Raw(raw_cell) => raw_cell.read(cx).id().clone(),
        }
    }

    pub fn current_source(&self, cx: &App) -> String {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).current_source(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).current_source(cx),
            Cell::Raw(raw_cell) => raw_cell.read(cx).source.clone(),
        }
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).to_nbformat_cell(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).to_nbformat_cell(cx),
            Cell::Raw(raw_cell) => raw_cell.read(cx).to_nbformat_cell(),
        }
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).is_dirty(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).is_dirty(cx),
            Cell::Raw(_) => false,
        }
    }

    pub fn load(
        cell: &nbformat::v4::Cell,
        languages: &Arc<LanguageRegistry>,
        notebook_language: Shared<Task<Option<Arc<Language>>>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        match cell {
            nbformat::v4::Cell::Markdown {
                id,
                metadata,
                source,
                ..
            } => {
                let source = source.concat();

                let entity = cx.new(|cx| {
                    MarkdownCell::new(
                        id.clone(),
                        metadata.clone(),
                        source,
                        languages.clone(),
                        window,
                        cx,
                    )
                });

                Cell::Markdown(entity)
            }
            nbformat::v4::Cell::Code {
                id,
                metadata,
                execution_count,
                source,
                outputs,
            } => {
                let text = source.concat();
                let outputs = convert_outputs(outputs, window, cx);

                Cell::Code(cx.new(|cx| {
                    CodeCell::new(
                        CellSource::Existing {
                            execution_count: *execution_count,
                            outputs,
                        },
                        id.clone(),
                        metadata.clone(),
                        text,
                        languages.clone(),
                        notebook_language,
                        window,
                        cx,
                    )
                }))
            }
            nbformat::v4::Cell::Raw {
                id,
                metadata,
                source,
            } => Cell::Raw(cx.new(|_| RawCell {
                id: id.clone(),
                metadata: metadata.clone(),
                source: source.concat(),
                selected: false,
                cell_position: None,
            })),
        }
    }

    pub(crate) fn move_to(&self, direction: MovementDirection, window: &mut Window, cx: &mut App) {
        fn move_in_editor(
            editor: &Entity<Editor>,
            direction: MovementDirection,
            window: &mut Window,
            cx: &mut App,
        ) {
            editor.update(cx, |editor, cx| {
                match direction {
                    MovementDirection::Start => {
                        editor.move_to_beginning(&Default::default(), window, cx);
                    }
                    MovementDirection::End => {
                        editor.move_to_end(&Default::default(), window, cx);
                    }
                }
                editor.focus_handle(cx).focus(window, cx);
            })
        }

        match self {
            Cell::Code(cell) => {
                cell.update(cx, |cell, cx| {
                    move_in_editor(&cell.editor, direction, window, cx)
                });
            }
            Cell::Markdown(cell) => {
                cell.update(cx, |cell, cx| {
                    cell.set_editing(true);
                    move_in_editor(&cell.editor, direction, window, cx);

                    cx.notify();
                });
            }
            _ => {}
        }
    }

    pub(crate) fn editor<'a>(&'a self, cx: &'a App) -> Option<&'a Entity<Editor>> {
        match self {
            Cell::Code(cell) => Some(cell.read(cx).editor()),
            Cell::Markdown(cell) => Some(cell.read(cx).editor()),
            _ => None,
        }
    }
}

pub trait RenderableCell: Render {
    const CELL_TYPE: CellType;

    fn id(&self) -> &CellId;
    fn cell_type(&self) -> CellType;
    fn metadata(&self) -> &CellMetadata;
    fn source(&self) -> &String;
    fn selected(&self) -> bool;
    fn set_selected(&mut self, selected: bool) -> &mut Self;
    fn selected_bg_color(&self, _window: &mut Window, cx: &mut Context<Self>) -> Hsla {
        if self.selected() {
            let mut color = cx.theme().colors().element_hover;
            color.fade_out(0.5);
            color
        } else {
            // Not sure if this is correct, previous was TODO: this is wrong
            gpui::transparent_black()
        }
    }
    fn control(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<CellControl> {
        None
    }

    fn cell_position_spacer(
        &self,
        is_first: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let cell_position = self.cell_position();

        if (cell_position == Some(&CellPosition::First) && is_first)
            || (cell_position == Some(&CellPosition::Last) && !is_first)
        {
            Some(div().flex().w_full().h(DynamicSpacing::Base12.px(cx)))
        } else {
            None
        }
    }

    fn gutter(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when_some(self.control(window, cx), |this, control| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_none()
                        .w(px(GUTTER_WIDTH))
                        .h(px(GUTTER_WIDTH + 12.0))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(control.button),
                )
            })
    }

    fn cell_position(&self) -> Option<&CellPosition>;
    fn set_cell_position(&mut self, position: CellPosition) -> &mut Self;
}

pub trait RunnableCell: RenderableCell {
    fn execution_count(&self) -> Option<i32>;
    fn set_execution_count(&mut self, count: i32) -> &mut Self;
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) -> ();
}

/// Creates a cell's buffer along with a task that keeps its injections resolved.
/// This task is subscribed to `LanguageRegistry`'s changes, so that the cell is re-parsed
/// whenever loaded languages change. This is a simpler version of what
/// `LspStore::maintain_buffer_languages` does for other project buffers, but this way does not
/// require registering each cell as a project buffer.
fn new_cell_buffer(
    source: &str,
    languages: Arc<LanguageRegistry>,
    cx: &mut App,
) -> (Entity<Buffer>, Task<()>) {
    let buffer = cx.new(|cx| {
        let buffer = Buffer::local(source, cx);
        buffer.set_language_registry(languages.clone());
        buffer
    });

    let weak_buffer = buffer.downgrade();
    let mut registry_changes = languages.subscribe();
    let reparse_task = cx.spawn(async move |cx| {
        while registry_changes.next().await.is_some() {
            let updated = weak_buffer.update(cx, |buffer, cx| {
                if buffer.contains_unknown_injections() {
                    buffer.reparse(cx, false);
                }
            });
            if updated.is_err() {
                break;
            }
        }
    });

    (buffer, reparse_task)
}

pub struct MarkdownCell {
    id: CellId,
    metadata: CellMetadata,
    image_cache: Entity<RetainAllImageCache>,
    source: String,
    editor: Entity<Editor>,
    markdown: Entity<Markdown>,
    editing: bool,
    selected: bool,
    cell_position: Option<CellPosition>,
    _editor_subscription: gpui::Subscription,
    _reparse_task: Task<()>,
}

impl EventEmitter<MarkdownCellEvent> for MarkdownCell {}

impl MarkdownCell {
    pub fn new(
        id: CellId,
        metadata: CellMetadata,
        source: String,
        languages: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (buffer, reparse_task) = new_cell_buffer(&source, languages.clone(), cx);
        let multi_buffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));

        let markdown_language = languages.language_for_name("Markdown");
        cx.spawn_in(window, async move |_this, cx| {
            if let Some(markdown) = markdown_language.await.log_err() {
                buffer.update(cx, |buffer, cx| {
                    buffer.set_language(Some(markdown), cx);
                });
            }
        })
        .detach();

        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::SizeByContent,
                },
                multi_buffer,
                None,
                window,
                cx,
            );

            editor.set_show_gutter(false, cx);
            editor.set_use_modal_editing(true);
            editor.disable_mouse_wheel_zoom();
            editor.disable_scrollbars_and_minimap(window, cx);
            editor
        });

        let markdown = cx.new(|cx| Markdown::new(source.clone().into(), None, None, cx));

        let editor_subscription =
            cx.subscribe(&editor, move |this, _editor, event, cx| match event {
                editor::EditorEvent::Blurred => {
                    if this.editing {
                        this.editing = false;
                        cx.emit(MarkdownCellEvent::FinishedEditing);
                        cx.notify();
                    }
                }
                _ => {}
            });

        let start_editing = source.is_empty();
        Self {
            id,
            metadata,
            image_cache: RetainAllImageCache::new(cx),
            source,
            editor,
            markdown,
            editing: start_editing,
            selected: false,
            cell_position: None,
            _editor_subscription: editor_subscription,
            _reparse_task: reparse_task,
        }
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn current_source(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default()
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).buffer().read(cx).is_dirty(cx)
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        let source = self.current_source(cx);
        let source_lines: Vec<String> = split_source_lines(&source);

        nbformat::v4::Cell::Markdown {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            source: source_lines,
            attachments: None,
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    pub fn set_editing(&mut self, editing: bool) {
        self.editing = editing;
    }

    pub fn reparse_markdown(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        let source = buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default();

        self.source = source.clone();
        self.markdown.update(cx, |markdown, cx| {
            markdown.reset(source.into(), cx);
        });
    }

    /// Called when user presses Shift+Enter or Ctrl+Enter while editing.
    /// Finishes editing and signals to move to the next cell.
    pub fn run(&mut self, cx: &mut Context<Self>) {
        if self.editing {
            self.editing = false;
            cx.emit(MarkdownCellEvent::FinishedEditing);
            cx.emit(MarkdownCellEvent::Run(self.id.clone()));
            cx.notify();
        }
    }
}

impl RenderableCell for MarkdownCell {
    const CELL_TYPE: CellType = CellType::Markdown;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Markdown
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn control(&self, _window: &mut Window, _: &mut Context<Self>) -> Option<CellControl> {
        None
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }
}

impl Render for MarkdownCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // If editing, show the editor
        if self.editing {
            return v_flex()
                .size_full()
                .children(self.cell_position_spacer(true, window, cx))
                .child(
                    h_flex()
                        .w_full()
                        .pr_6()
                        .rounded_xs()
                        .items_start()
                        .gap(DynamicSpacing::Base08.rems(cx))
                        .bg(self.selected_bg_color(window, cx))
                        .child(self.gutter(window, cx))
                        .child(
                            div()
                                .flex_1()
                                .p_3()
                                .bg(cx.theme().colors().editor_background)
                                .rounded_sm()
                                .child(self.editor.clone())
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|_this, _event, _window, _cx| {
                                        // Prevent the click from propagating
                                    }),
                                ),
                        ),
                )
                .children(self.cell_position_spacer(false, window, cx));
        }

        // Preview mode - show rendered markdown

        let style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);

        v_flex()
            .size_full()
            .children(self.cell_position_spacer(true, window, cx))
            .child(
                h_flex()
                    .w_full()
                    .pr_6()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        v_flex()
                            .image_cache(self.image_cache.clone())
                            .id("markdown-content")
                            .size_full()
                            .flex_1()
                            .p_3()
                            .font_ui(cx)
                            .text_size(TextSize::Default.rems(cx))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.editing = true;
                                window.focus(&this.editor.focus_handle(cx), cx);
                                cx.notify();
                            }))
                            .child(MarkdownElement::new(self.markdown.clone(), style)),
                    ),
            )
            .children(self.cell_position_spacer(false, window, cx))
    }
}

pub struct CodeCell {
    id: CellId,
    metadata: CellMetadata,
    execution_count: Option<i32>,
    source: String,
    editor: Entity<editor::Editor>,
    outputs: Vec<CellOutput>,
    selected: bool,
    cell_position: Option<CellPosition>,
    _language_task: Task<()>,
    _reparse_task: Task<()>,
    execution_start_time: Option<Instant>,
    execution_duration: Option<Duration>,
    is_executing: bool,
    /// Set by `clear_output(wait=True)`: the outputs are cleared when the next
    /// one arrives rather than right away, as `ExecutionView` does.
    clear_on_next_output: bool,
}

impl EventEmitter<CellEvent> for CodeCell {}

pub(super) enum CellSource {
    /// Crate a new empty cell
    None,
    /// Backed by an existing notebook cell
    Existing {
        execution_count: Option<i32>,
        outputs: Vec<CellOutput>,
    },
}

impl CellSource {
    fn into_outputs(self) -> (Option<i32>, Vec<CellOutput>) {
        match self {
            CellSource::Existing {
                execution_count,
                outputs,
            } => (execution_count, outputs),
            CellSource::None => Default::default(),
        }
    }
}

impl CodeCell {
    pub(super) fn new(
        cell_source: CellSource,
        id: CellId,
        metadata: CellMetadata,
        source: String,
        languages: Arc<LanguageRegistry>,
        notebook_language: Shared<Task<Option<Arc<Language>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (buffer, reparse_task) = new_cell_buffer(&source, languages, cx);
        let multi_buffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));

        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::SizeByContent,
                },
                multi_buffer,
                None,
                window,
                cx,
            );

            editor.disable_mouse_wheel_zoom();
            editor.disable_scrollbars_and_minimap(window, cx);
            editor.set_text(source.clone(), window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_use_modal_editing(true);
            editor
        });

        let language_task = cx.spawn_in(window, async move |_this, cx| {
            let language = notebook_language.await;
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(language.clone(), cx);
            });
        });

        let (execution_count, outputs) = cell_source.into_outputs();

        Self {
            id,
            metadata,
            execution_count,
            source,
            editor,
            outputs,
            selected: false,
            cell_position: None,
            execution_start_time: None,
            execution_duration: None,
            is_executing: false,
            clear_on_next_output: false,
            _language_task: language_task,
            _reparse_task: reparse_task,
        }
    }

    pub fn set_language(&mut self, language: Option<Arc<Language>>, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.buffer().update(cx, |buffer, cx| {
                if let Some(buffer) = buffer.as_singleton() {
                    buffer.update(cx, |buffer, cx| {
                        buffer.set_language(language, cx);
                    });
                }
            });
        });
    }

    pub fn editor(&self) -> &Entity<editor::Editor> {
        &self.editor
    }

    pub fn current_source(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default()
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).buffer().read(cx).is_dirty(cx)
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        let source = self.current_source(cx);
        let source_lines: Vec<String> = split_source_lines(&source);

        let outputs = self.outputs_to_nbformat();

        nbformat::v4::Cell::Code {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            execution_count: self.execution_count,
            source: source_lines,
            outputs,
        }
    }

    fn outputs_to_nbformat(&self) -> Vec<nbformat::v4::Output> {
        self.outputs
            .iter()
            .map(|output| output.serialized.clone())
            .collect()
    }

    pub fn has_outputs(&self) -> bool {
        !self.outputs.is_empty()
    }

    pub fn clear_outputs(&mut self) {
        self.outputs.clear();
        self.clear_on_next_output = false;
        self.execution_duration = None;
    }

    fn push_output(&mut self, output: CellOutput) {
        if self.clear_on_next_output {
            self.outputs.clear();
            self.clear_on_next_output = false;
        }
        self.outputs.push(output);
    }

    /// Called when the notebook starts a new kernel. The outputs stay, but
    /// display IDs belong to the old kernel session, and an execution the old
    /// kernel was running will never send the reply that finishes it.
    pub fn end_kernel_session(&mut self) {
        for output in &mut self.outputs {
            output.display = None;
        }
        self.execution_start_time = None;
        self.is_executing = false;
    }

    /// Applies an `update_display_data` message to every output of this cell
    /// that carries its display ID from the same kernel session. The kernel may
    /// send it from any cell's execution, so the notebook passes it to all of them.
    pub fn update_display_data(
        &mut self,
        update: &UpdateDisplayData,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(display_id) = update.transient.display_id.clone() else {
            return;
        };
        let key = DisplayKey {
            session: session.to_string(),
            display_id,
        };
        let mut updated = false;
        for output in &mut self.outputs {
            if output.display.as_ref() == Some(&key) {
                output.update(update, window, cx);
                updated = true;
            }
        }
        if updated {
            cx.notify();
        }
    }

    pub fn start_execution(&mut self) {
        self.execution_start_time = Some(Instant::now());
        self.execution_duration = None;
        self.is_executing = true;
    }

    pub fn finish_execution(&mut self) {
        if let Some(start_time) = self.execution_start_time.take() {
            self.execution_duration = Some(start_time.elapsed());
        }
        self.is_executing = false;
    }

    pub fn is_executing(&self) -> bool {
        self.is_executing
    }

    /// Displays a kernel-level failure (e.g. the kernel failed to launch because
    /// Python is not installed) as an error output on this cell, so the user gets
    /// feedback instead of a spinner that never resolves.
    pub fn show_kernel_error(
        &mut self,
        error_message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.outputs.push(CellOutput::from_nbformat(
            nbformat::v4::Output::Error(nbformat::v4::ErrorOutput {
                ename: "Kernel Error".to_string(),
                evalue: "cell could not be executed".to_string(),
                traceback: error_message.lines().map(|line| line.to_string()).collect(),
            }),
            window,
            cx,
        ));
        self.execution_start_time = None;
        self.is_executing = false;
        cx.notify();
    }

    pub fn execution_duration(&self) -> Option<Duration> {
        self.execution_duration
    }

    fn format_duration(duration: Duration) -> String {
        let total_secs = duration.as_secs_f64();
        if total_secs < 1.0 {
            format!("{:.0}ms", duration.as_millis())
        } else if total_secs < 60.0 {
            format!("{:.1}s", total_secs)
        } else {
            let minutes = (total_secs / 60.0).floor() as u64;
            let secs = total_secs % 60.0;
            format!("{}m {:.1}s", minutes, secs)
        }
    }

    pub fn handle_message(
        &mut self,
        message: &JupyterMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &message.content {
            JupyterMessageContent::StreamContent(stream) => {
                self.push_output(CellOutput::from_nbformat(
                    nbformat::v4::Output::Stream {
                        name: match stream.name {
                            Stdio::Stdout => "stdout".to_string(),
                            Stdio::Stderr => "stderr".to_string(),
                        },
                        text: nbformat::v4::MultilineString(stream.text.clone()),
                    },
                    window,
                    cx,
                ));
            }
            JupyterMessageContent::DisplayData(display_data) => {
                self.push_output(
                    CellOutput::from_nbformat(
                        nbformat::v4::Output::DisplayData(nbformat::v4::DisplayData {
                            data: display_data.data.clone(),
                            metadata: display_data.metadata.clone(),
                        }),
                        window,
                        cx,
                    )
                    .with_display_id(display_data.transient.as_ref(), &message.header.session),
                );
            }
            JupyterMessageContent::ExecuteResult(execute_result) => {
                self.push_output(
                    CellOutput::from_nbformat(
                        nbformat::v4::Output::ExecuteResult(nbformat::v4::ExecuteResult {
                            execution_count: execute_result.execution_count,
                            data: execute_result.data.clone(),
                            metadata: execute_result.metadata.clone(),
                        }),
                        window,
                        cx,
                    )
                    .with_display_id(execute_result.transient.as_ref(), &message.header.session),
                );
            }
            JupyterMessageContent::ClearOutput(options) => {
                if options.wait {
                    self.clear_on_next_output = true;
                } else {
                    self.outputs.clear();
                    self.clear_on_next_output = false;
                }
            }
            JupyterMessageContent::ExecuteInput(input) => {
                self.execution_count = serde_json::to_value(&input.execution_count)
                    .ok()
                    .and_then(|v| v.as_i64())
                    .map(|v| v as i32);
            }
            JupyterMessageContent::ExecuteReply(_) => {
                self.finish_execution();
            }
            JupyterMessageContent::ErrorOutput(error) => {
                self.push_output(CellOutput::from_nbformat(
                    nbformat::v4::Output::Error(nbformat::v4::ErrorOutput {
                        ename: error.ename.clone(),
                        evalue: error.evalue.clone(),
                        traceback: error.traceback.clone(),
                    }),
                    window,
                    cx,
                ));
            }
            _ => {}
        }
        cx.notify();
    }

    pub fn gutter_output(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when(self.has_outputs(), |this| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_none()
                        .w(px(GUTTER_WIDTH))
                        .h(px(GUTTER_WIDTH + 12.0))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(IconButton::new("control", IconName::Ellipsis)),
                )
            })
    }
}

impl RenderableCell for CodeCell {
    const CELL_TYPE: CellType = CellType::Code;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Code
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn control(&self, _window: &mut Window, cx: &mut Context<Self>) -> Option<CellControl> {
        let control_type = if self.is_executing {
            CellControlType::StopCell
        } else if self.has_outputs() {
            CellControlType::RerunCell
        } else {
            CellControlType::RunCell
        };

        Some(
            CellControl::new(control_type.id(), control_type).on_click(cx.listener(
                move |this, _, window, cx| {
                    if this.is_executing {
                        window.dispatch_action(Box::new(InterruptKernel), cx);
                    } else {
                        this.run(window, cx);
                    }
                },
            )),
        )
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }

    fn gutter(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();
        let execution_count = self.execution_count;

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when_some(self.control(window, cx), |this, control| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_col()
                        .w(px(GUTTER_WIDTH))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(control.button)
                        .when_some(execution_count, |this, count| {
                            this.child(
                                div()
                                    .mt_1()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(format!("{}", count)),
                            )
                        }),
                )
            })
    }
}

impl RunnableCell for CodeCell {
    fn run(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(CellEvent::Run(self.id.clone()));
    }

    fn execution_count(&self) -> Option<i32> {
        self.execution_count.filter(|&count| count > 0)
    }

    fn set_execution_count(&mut self, count: i32) -> &mut Self {
        self.execution_count = Some(count);
        self
    }
}

impl Render for CodeCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let output_max_height = ReplSettings::get_global(cx).output_max_height_lines;
        let output_max_height = if output_max_height > 0 {
            Some(window.line_height() * output_max_height as f32)
        } else {
            None
        };
        let output_max_width =
            plain::max_width_for_columns(ReplSettings::get_global(cx).max_columns, window, cx);
        // get the language from the editor's buffer
        let language_name = self
            .editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).language())
            .map(|lang| lang.name().to_string());

        v_flex()
            .size_full()
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(true, window, cx))
            // Editor portion
            .child(
                h_flex()
                    .w_full()
                    .pr_6()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        div().py_1p5().w_full().child(
                            div()
                                .relative()
                                .flex()
                                .size_full()
                                .flex_1()
                                .py_3()
                                .px_5()
                                .rounded_lg()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .bg(cx.theme().colors().editor_background)
                                .child(div().w_full().child(self.editor.clone()))
                                // lang badge in top-right corner
                                .when_some(language_name, |this, name| {
                                    this.child(
                                        div()
                                            .absolute()
                                            .top_1()
                                            .right_2()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(cx.theme().colors().element_background.opacity(0.7))
                                            .text_xs()
                                            .text_color(cx.theme().colors().text_muted)
                                            .child(name),
                                    )
                                }),
                        ),
                    ),
            )
            .when(
                self.has_outputs() || self.execution_duration.is_some() || self.is_executing,
                |this| {
                    let execution_time_label = self.execution_duration.map(Self::format_duration);
                    let is_executing = self.is_executing;
                    this.child(
                        h_flex()
                            .w_full()
                            .pr_6()
                            .rounded_xs()
                            .items_start()
                            .gap(DynamicSpacing::Base08.rems(cx))
                            .bg(self.selected_bg_color(window, cx))
                            .child(self.gutter_output(window, cx))
                            .child(
                                div().py_1p5().w_full().child(
                                    v_flex()
                                        .size_full()
                                        .flex_1()
                                        .py_3()
                                        .px_5()
                                        .rounded_lg()
                                        .border_1()
                                        // execution status/time at the TOP
                                        .when(
                                            is_executing || execution_time_label.is_some(),
                                            |this| {
                                                let time_element = if is_executing {
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            Icon::new(IconName::ArrowCircle)
                                                                .size(IconSize::XSmall)
                                                                .color(Color::Warning)
                                                                .with_rotate_animation(2)
                                                                .into_any_element(),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(
                                                                    cx.theme().colors().text_muted,
                                                                )
                                                                .child("Running..."),
                                                        )
                                                        .into_any_element()
                                                } else if let Some(duration_text) =
                                                    execution_time_label.clone()
                                                {
                                                    h_flex()
                                                        .gap_1()
                                                        .items_center()
                                                        .child(
                                                            Icon::new(IconName::Check)
                                                                .size(IconSize::XSmall)
                                                                .color(Color::Success),
                                                        )
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .text_color(
                                                                    cx.theme().colors().text_muted,
                                                                )
                                                                .child(duration_text),
                                                        )
                                                        .into_any_element()
                                                } else {
                                                    div().into_any_element()
                                                };
                                                this.child(div().mb_2().child(time_element))
                                            },
                                        )
                                        // output at bottom
                                        .child(
                                            div()
                                                .id((
                                                    ElementId::from(self.id.to_string()),
                                                    "output-scroll",
                                                ))
                                                .w_full()
                                                .when_some(output_max_width, |div, max_width| {
                                                    div.max_w(max_width).overflow_x_scroll()
                                                })
                                                .when_some(output_max_height, |div, max_height| {
                                                    div.max_h(max_height).overflow_y_scroll()
                                                })
                                                .children(self.outputs.iter().map(|output| {
                                                    div().children(output.view.content(window, cx))
                                                })),
                                        ),
                                ),
                            ),
                    )
                },
            )
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(false, window, cx))
    }
}

pub struct RawCell {
    id: CellId,
    metadata: CellMetadata,
    source: String,
    selected: bool,
    cell_position: Option<CellPosition>,
}

impl RawCell {
    pub fn to_nbformat_cell(&self) -> nbformat::v4::Cell {
        let source_lines: Vec<String> = split_source_lines(&self.source);

        nbformat::v4::Cell::Raw {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            source: source_lines,
        }
    }
}

impl RenderableCell for RawCell {
    const CELL_TYPE: CellType = CellType::Raw;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Raw
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }
}

impl Render for RawCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(true, window, cx))
            .child(
                h_flex()
                    .w_full()
                    .pr_2()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        div()
                            .flex()
                            .size_full()
                            .flex_1()
                            .p_3()
                            .font_ui(cx)
                            .text_size(TextSize::Default.rems(cx))
                            .child(self.source.clone()),
                    ),
            )
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(false, window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use collections::HashSet;
    use futures::FutureExt as _;
    use gpui::TestAppContext;
    use indoc::indoc;
    use jupyter_protocol::{ExecutionCount, Media, MediaType};
    use language::LanguageConfig;
    use settings::SettingsStore;

    // A 1x1 transparent PNG, the smallest thing `ImageView` will accept.
    const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }

    fn empty_metadata() -> CellMetadata {
        serde_json::from_value(serde_json::json!({})).unwrap()
    }

    fn code_cell(outputs: Vec<nbformat::v4::Output>) -> nbformat::v4::Cell {
        nbformat::v4::Cell::Code {
            id: "cell-1".to_string().try_into().unwrap(),
            metadata: empty_metadata(),
            execution_count: Some(1),
            source: vec!["print('hi')".to_string()],
            outputs,
        }
    }

    fn round_trip(
        cell: &nbformat::v4::Cell,
        cx: &mut TestAppContext,
    ) -> (Vec<nbformat::v4::Output>, Vec<String>) {
        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        let cx = cx.add_empty_window();
        let loaded = cx.update(|window, cx| {
            let language = Task::ready(None).shared();
            Cell::load(cell, &languages, language, window, cx)
        });

        cx.update(|_, cx| match loaded.to_nbformat_cell(cx) {
            nbformat::v4::Cell::Code {
                outputs, source, ..
            } => (outputs, source),
            _ => panic!("expected a code cell"),
        })
    }

    // Rich outputs used to be dropped on save: `Output` renders only the richest
    // mime type in a bundle, and images, tables and HTML had no path back to
    // nbformat at all, so `filter_map` silently discarded them.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_rich_outputs_survive_a_round_trip(cx: &mut TestAppContext) {
        init_test(cx);

        let mut image_data = Media::default();
        image_data
            .content
            .push(MediaType::Png(PNG_BASE64.to_string()));
        let mut html_data = Media::default();
        html_data.content.push(MediaType::Html(
            "<table><tr><td>1</td></tr></table>".to_string(),
        ));
        html_data.content.push(MediaType::Plain("   1".to_string()));

        let original = vec![
            nbformat::v4::Output::DisplayData(nbformat::v4::DisplayData {
                data: image_data,
                metadata: serde_json::Map::new(),
            }),
            nbformat::v4::Output::ExecuteResult(nbformat::v4::ExecuteResult {
                execution_count: ExecutionCount::new(1),
                data: html_data,
                metadata: serde_json::Map::new(),
            }),
        ];

        let (saved, _) = round_trip(&code_cell(original.clone()), cx);

        assert_eq!(
            saved.len(),
            original.len(),
            "no output may be dropped on save"
        );
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::to_value(&original).unwrap(),
            "outputs must be written back unchanged"
        );
    }

    // An `execute_result` used to be rewritten as `display_data`, losing its
    // `execution_count`, because the saved form was re-derived from the view.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_execute_result_keeps_its_output_type(cx: &mut TestAppContext) {
        init_test(cx);

        let mut data = Media::default();
        data.content.push(MediaType::Plain("42".to_string()));
        let original = vec![nbformat::v4::Output::ExecuteResult(
            nbformat::v4::ExecuteResult {
                execution_count: ExecutionCount::new(7),
                data,
                metadata: serde_json::Map::new(),
            },
        )];

        let (saved, _) = round_trip(&code_cell(original), cx);

        match saved.as_slice() {
            [nbformat::v4::Output::ExecuteResult(result)] => {
                assert_eq!(result.execution_count, ExecutionCount::new(7));
            }
            other => panic!("expected one execute_result, got {other:?}"),
        }
    }

    // A `stderr` stream used to be relabelled `stdout` on save.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_stream_keeps_its_name(cx: &mut TestAppContext) {
        init_test(cx);

        let original = vec![nbformat::v4::Output::Stream {
            name: "stderr".to_string(),
            text: nbformat::v4::MultilineString("a warning\n".to_string()),
        }];

        let (saved, _) = round_trip(&code_cell(original), cx);

        match saved.as_slice() {
            [nbformat::v4::Output::Stream { name, .. }] => assert_eq!(name, "stderr"),
            other => panic!("expected one stream output, got {other:?}"),
        }
    }

    // Saving used to append a newline to every line of every cell, rewriting the
    // whole file the first time a notebook was saved.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_source_lines_do_not_gain_a_trailing_newline(cx: &mut TestAppContext) {
        init_test(cx);

        let cell = nbformat::v4::Cell::Code {
            id: "cell-1".to_string().try_into().unwrap(),
            metadata: empty_metadata(),
            execution_count: Some(1),
            source: vec!["import os\n".to_string(), "print(os.name)".to_string()],
            outputs: Vec::new(),
        };

        let (_, source) = round_trip(&cell, cx);

        assert_eq!(source, vec!["import os\n", "print(os.name)"]);
    }

    #[test]
    fn test_split_source_lines() {
        assert_eq!(split_source_lines(""), Vec::<String>::new());
        assert_eq!(split_source_lines("one"), vec!["one"]);
        assert_eq!(split_source_lines("one\n"), vec!["one\n"]);
        assert_eq!(split_source_lines("one\ntwo"), vec!["one\n", "two"]);
        assert_eq!(
            split_source_lines("one\ntwo\n"),
            vec!["one\n", "two\n"],
            "a trailing newline belongs to the last line, not a new empty one"
        );
    }

    fn plain_text(text: &str) -> Media {
        let mut data = Media::default();
        data.content.push(MediaType::Plain(text.to_string()));
        data
    }

    fn html_and_plain(text: &str) -> Media {
        let mut data = Media::default();
        data.content.push(MediaType::Html(format!("<b>{text}</b>")));
        data.content.push(MediaType::Plain(text.to_string()));
        data
    }

    const KERNEL_SESSION: &str = "kernel-session";

    fn kernel_message(content: impl Into<JupyterMessageContent>) -> JupyterMessage {
        let mut message = JupyterMessage::new(content, None);
        message.header.session = KERNEL_SESSION.to_string();
        message
    }

    fn display_data(data: Media, display_id: Option<&str>) -> JupyterMessage {
        kernel_message(jupyter_protocol::DisplayData {
            data,
            metadata: serde_json::Map::new(),
            transient: display_id.map(|display_id| Transient {
                display_id: Some(display_id.to_string()),
            }),
        })
    }

    fn clear_output(wait: bool) -> JupyterMessage {
        kernel_message(jupyter_protocol::ClearOutput { wait })
    }

    // Feeds kernel messages to a new code cell through its message handler
    // and returns the outputs it would save.
    fn outputs_after_messages(
        messages: Vec<JupyterMessage>,
        updates: Vec<UpdateDisplayData>,
        cx: &mut TestAppContext,
    ) -> Vec<nbformat::v4::Output> {
        init_test(cx);
        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                CodeCell::new(
                    CellSource::None,
                    uuid::Uuid::new_v4().into(),
                    serde_json::from_str("{}").unwrap(),
                    String::new(),
                    languages,
                    Task::ready(None).shared(),
                    window,
                    cx,
                )
            })
        });
        cell.update_in(cx, |cell, window, cx| {
            for message in &messages {
                cell.handle_message(message, window, cx);
            }
            for update in &updates {
                cell.update_display_data(update, KERNEL_SESSION, window, cx);
            }
        });
        cell.read_with(cx, |cell, _| cell.outputs_to_nbformat())
    }

    fn display_data_output(data: Media) -> nbformat::v4::Output {
        nbformat::v4::Output::DisplayData(nbformat::v4::DisplayData {
            data,
            metadata: serde_json::Map::new(),
        })
    }

    // `clear_output()` used to be ignored, so saving wrote outputs the kernel
    // had already cleared.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_clear_output_removes_saved_outputs(cx: &mut TestAppContext) {
        let saved = outputs_after_messages(
            vec![display_data(plain_text("old"), None), clear_output(false)],
            Vec::new(),
            cx,
        );

        assert!(saved.is_empty(), "cleared outputs were saved: {saved:?}");
    }

    // `clear_output(wait=True)` clears when the next output arrives, so only
    // the replacement is saved.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_clear_output_wait_keeps_only_the_next_output(cx: &mut TestAppContext) {
        let saved = outputs_after_messages(
            vec![
                display_data(html_and_plain("old"), None),
                clear_output(true),
                display_data(html_and_plain("new"), None),
            ],
            Vec::new(),
            cx,
        );

        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::to_value(vec![display_data_output(html_and_plain("new"))]).unwrap(),
        );
    }

    // `update_display_data` used to be ignored, so saving wrote the original
    // output instead of its replacement.
    // https://github.com/zed-industries/zed/pull/63064
    #[gpui::test]
    async fn test_update_display_data_replaces_saved_output(cx: &mut TestAppContext) {
        let mut update = UpdateDisplayData::new(html_and_plain("new"), "progress");
        update
            .metadata
            .insert("updated".to_string(), serde_json::json!(true));

        let saved = outputs_after_messages(
            vec![
                display_data(html_and_plain("old"), Some("progress")),
                display_data(plain_text("other"), Some("other")),
            ],
            vec![update],
            cx,
        );

        let mut updated_metadata = serde_json::Map::new();
        updated_metadata.insert("updated".to_string(), serde_json::json!(true));
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::to_value(vec![
                nbformat::v4::Output::DisplayData(nbformat::v4::DisplayData {
                    data: html_and_plain("new"),
                    metadata: updated_metadata,
                }),
                display_data_output(plain_text("other")),
            ])
            .unwrap(),
            "only the targeted output changes, and no transient data is saved"
        );
    }

    /// Returns markdown-inline language for immediate registration into a buffer's language repo.
    fn markdown_inline_lang() -> Language {
        Language::new(
            LanguageConfig {
                name: "Markdown-Inline".into(),
                hidden: true,
                ..LanguageConfig::default()
            },
            Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        )
        .with_highlights_query("(emphasis) @emphasis")
        .unwrap()
    }

    /// Registers Markdown-Inline the way the app does: available by name, but
    /// only loaded once a buffer's injection first asks for it.
    fn register_markdown_inline_lazily(languages: &LanguageRegistry) {
        languages.register_native_grammars([("markdown-inline", tree_sitter_md::INLINE_LANGUAGE)]);
        languages.register_test_language(LanguageConfig {
            name: "Markdown-Inline".into(),
            grammar: Some("markdown-inline".into()),
            hidden: true,
            ..LanguageConfig::default()
        });
    }

    fn assert_layer_languages(editor: &Entity<Editor>, expected_langs: &[&str], cx: &App) {
        let buffer = editor.read(cx).buffer().read(cx).as_singleton().unwrap();
        let snapshot = buffer.read(cx).snapshot();
        let actual = snapshot
            .syntax_layers_languages()
            .map(|language| language.name().to_string())
            .collect::<HashSet<String>>();

        let expected = expected_langs
            .iter()
            .map(|name| name.to_string())
            .collect::<HashSet<String>>();
        assert_eq!(
            expected, actual,
            "cell languages mismatch: expected {expected:?}, got {actual:?}"
        )
    }

    fn run_cell_language_test(cx: &mut TestAppContext, cell_source: &str, expected_langs: &[&str]) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));

        languages.add(languages::json_lang());
        languages.add(languages::rust_lang());
        languages.add(languages::markdown_lang());
        languages.add(Arc::new(markdown_inline_lang()));

        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                MarkdownCell::new(
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    cell_source.to_string(),
                    languages,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, expected_langs, cx)
        });
    }

    #[gpui::test]
    fn test_markdown_cell_parses_injections(cx: &mut TestAppContext) {
        run_cell_language_test(cx, "Hello, World!", &["Markdown", "Markdown-Inline"]);
        run_cell_language_test(
            cx,
            indoc! {r#"
                Some *emphasized* text
                ```json
                { "foo": "bar" }
                ```
            "#},
            &["Markdown", "Markdown-Inline", "JSON"],
        );
        run_cell_language_test(
            cx,
            indoc! {r#"
                ```json
                [ "a", "b", { "foo": "bar" }]
                ```
                ```rs
                fn main() {
                    println!("Hello, World!");
                }
                ```
            "#},
            &["Markdown", "JSON", "Rust"],
        );
    }

    #[gpui::test]
    fn test_markdown_cell_parses_lazily_loaded_injections(cx: &mut TestAppContext) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        languages.add(languages::markdown_lang());
        register_markdown_inline_lazily(&languages);

        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                MarkdownCell::new(
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    "Some *emphasized* text".to_string(),
                    languages,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, &["Markdown", "Markdown-Inline"], cx)
        });
    }

    #[gpui::test]
    fn test_code_cell_parses_lazily_loaded_injections(cx: &mut TestAppContext) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        languages.add(languages::markdown_lang());
        register_markdown_inline_lazily(&languages);

        // Any kernel language can inject others; Markdown is the injecting
        // language available to these tests.
        let notebook_language = Task::ready(Some(languages::markdown_lang())).shared();
        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                CodeCell::new(
                    CellSource::None,
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    "Some *emphasized* text".to_string(),
                    languages,
                    notebook_language,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, &["Markdown", "Markdown-Inline"], cx)
        });
    }
}
