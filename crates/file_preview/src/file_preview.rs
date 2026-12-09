//! A tab for a file that has a rendered form (an SVG image, a Markdown document): it shows the
//! source in an editor, the rendering, or both side by side, and switches between them in place.

use std::any::{Any, TypeId};
use std::marker::PhantomData;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, AnyElement, AnyEntity, AnyView, App, AppContext as _, Context, Entity, EntityId,
    EventEmitter, FocusHandle, Focusable, Font, Global, IntoElement, ParentElement, Pixels, Point,
    Render, SharedString, Styled, Subscription, Task, WeakEntity, Window, actions, div,
};
use language::{Buffer, HighlightedText};
use multi_buffer::MultiBuffer;
use project::{Project, ProjectEntryId, ProjectPath};
use ui::prelude::*;
use workspace::item::{
    Item, ItemBufferKind, ItemEvent, ItemHandle, ProjectItem, SaveOptions, SerializableItem,
    TabContentParams,
};
use workspace::searchable::SearchableItemHandle;
use workspace::{ItemId, ItemNavHistory, Pane, ToolbarItemLocation, Workspace, WorkspaceId};

actions!(
    file_preview,
    [
        /// Shows only the source of the file.
        ShowText,
        /// Shows the source and the rendered file side by side.
        ShowSplit,
        /// Shows only the rendered file.
        ShowRendered
    ]
);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Text,
    Split,
    Rendered,
}

/// A request from a preview to the tab that hosts it.
pub enum PreviewRequest {
    ShowText,
}

/// A kind of file that opens in a [`FilePreviewView`].
pub trait FilePreview: 'static + Sized {
    /// Stored in the workspace session to restore the tab; must not change between versions.
    const SERIALIZED_KIND: &'static str;
    const TELEMETRY_EVENT: &'static str;

    type Preview: Render + EventEmitter<PreviewRequest>;
    /// The existing "open preview" action: switches the tab to [`ViewMode::Rendered`].
    type OpenPreview: Action;
    /// The existing "open preview to the side" action: switches the tab to [`ViewMode::Split`].
    type OpenPreviewToTheSide: Action;

    fn is_preview_path(path: &Path, project: &Project, cx: &App) -> bool;

    /// The mode of the first tab of this kind after Zed starts.
    fn initial_mode(cx: &App) -> ViewMode;

    fn new_preview(
        buffer: Entity<Buffer>,
        editor: Entity<Editor>,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<Self::Preview>;

    /// The preview's own focus handle, if it has one; otherwise the tab tracks focus around it.
    fn preview_focus_handle(_preview: &Entity<Self::Preview>, _cx: &App) -> Option<FocusHandle> {
        None
    }

    fn preview_searchable(
        _preview: &Entity<Self::Preview>,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        None
    }

    /// Called when [`ViewMode::Text`] hides the preview or another mode shows it again. A hidden
    /// preview should put off updating to the file's edits until it's shown.
    fn set_preview_hidden(
        _preview: &Entity<Self::Preview>,
        _hidden: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    /// Called in [`ViewMode::Split`] when the user scrolls the editor.
    fn editor_scrolled(
        _preview: &Entity<Self::Preview>,
        _editor: &Entity<Editor>,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }
}

/// Registers the tab for files of kind `P`.
pub fn register<P: FilePreview>(cx: &mut App) {
    workspace::register_project_item::<FilePreviewView<P>>(cx);
    workspace::register_serializable_item::<FilePreviewView<P>>(cx);
    cx.default_global::<FilePreviewKinds>().0.push(|view| {
        let view = view.clone().downcast::<FilePreviewView<P>>().ok()?;
        Some(Rc::new(view) as Rc<dyn FilePreviewHandle>)
    });
}

#[derive(Default)]
struct FilePreviewKinds(Vec<fn(&AnyView) -> Option<Rc<dyn FilePreviewHandle>>>);

impl Global for FilePreviewKinds {}

/// A [`FilePreviewView`] of any kind, for code that doesn't know the kind.
pub trait FilePreviewHandle {
    fn mode(&self, cx: &App) -> ViewMode;
    fn set_mode(&self, mode: ViewMode, window: &mut Window, cx: &mut App);
    fn editor(&self, cx: &App) -> Entity<Editor>;
    fn observe(&self, callback: Box<dyn Fn(&mut App)>, cx: &mut App) -> Subscription;
}

impl<P: FilePreview> FilePreviewHandle for Entity<FilePreviewView<P>> {
    fn mode(&self, cx: &App) -> ViewMode {
        self.read(cx).mode
    }

    fn set_mode(&self, mode: ViewMode, window: &mut Window, cx: &mut App) {
        self.update(cx, |view, cx| view.set_mode(mode, window, cx));
    }

    fn editor(&self, cx: &App) -> Entity<Editor> {
        self.read(cx).editor.clone()
    }

    fn observe(&self, callback: Box<dyn Fn(&mut App)>, cx: &mut App) -> Subscription {
        cx.observe(self, move |_, cx| callback(cx))
    }
}

/// Returns the item as a [`FilePreviewView`] of any registered kind.
pub fn file_preview_for_item(item: &dyn ItemHandle, cx: &App) -> Option<Rc<dyn FilePreviewHandle>> {
    let view = item.to_any_view();
    cx.try_global::<FilePreviewKinds>()?
        .0
        .iter()
        .find_map(|downcast| downcast(&view))
}

/// A file of kind `P` opened from the project, before a view is built for it.
pub struct PreviewFile<P> {
    buffer: Entity<Buffer>,
    _kind: PhantomData<fn() -> P>,
}

impl<P: FilePreview> project::ProjectItem for PreviewFile<P> {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        if !P::is_preview_path(path.path.as_std_path(), project.read(cx), cx) {
            return None;
        }
        let open_buffer = project.update(cx, |project, cx| project.open_buffer(path.clone(), cx));
        Some(cx.spawn(async move |cx| {
            let buffer = open_buffer.await?;
            Ok(cx.new(|_| PreviewFile {
                buffer,
                _kind: PhantomData,
            }))
        }))
    }

    fn entry_id(&self, cx: &App) -> Option<ProjectEntryId> {
        project::ProjectItem::entry_id(self.buffer.read(cx), cx)
    }

    fn project_path(&self, cx: &App) -> Option<ProjectPath> {
        project::ProjectItem::project_path(self.buffer.read(cx), cx)
    }

    // The pane asks the view's own project items (the buffer) whether they are dirty,
    // and this wrapper has no `App` to read the buffer with.
    fn is_dirty(&self) -> bool {
        false
    }
}

/// The mode chosen last in any tab of kind `P`; new tabs start in it until Zed restarts.
struct LastMode<P> {
    mode: ViewMode,
    _kind: PhantomData<fn() -> P>,
}

impl<P: 'static> Global for LastMode<P> {}

/// A tab for a file of kind `P` that shows its source, its rendering, or both.
pub struct FilePreviewView<P: FilePreview> {
    buffer: Entity<Buffer>,
    editor: Entity<Editor>,
    // Built the first time the mode shows it, once the tab is in a workspace: some previews need
    // the workspace.
    preview: Option<Entity<P::Preview>>,
    preview_focus_handle: FocusHandle,
    mode: ViewMode,
    workspace: WeakEntity<Workspace>,
    _preview_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl<P: FilePreview> FilePreviewView<P> {
    fn new(
        project: Entity<Project>,
        buffer: Entity<Buffer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = cx.new(|cx| Editor::for_buffer(buffer.clone(), Some(project), window, cx));
        let mode = Self::mode_for_new_view(cx);
        Self::with_editor(buffer, editor, mode, window, cx)
    }

    fn mode_for_new_view(cx: &App) -> ViewMode {
        cx.try_global::<LastMode<P>>()
            .map(|last| last.mode)
            .unwrap_or_else(|| P::initial_mode(cx))
    }

    fn with_editor(
        buffer: Entity<Buffer>,
        editor: Entity<Editor>,
        mode: ViewMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let item_id = cx.entity_id().as_u64() as ItemId;
        editor.update(cx, |editor, _| {
            editor.set_serialization_item_id(Some(item_id))
        });
        let editor_subscription = cx.subscribe_in(
            &editor,
            window,
            |this, editor, event: &EditorEvent, window, cx| {
                if let EditorEvent::ScrollPositionChanged { local: true, .. } = event
                    && this.mode == ViewMode::Split
                    && let Some(preview) = &this.preview
                {
                    P::editor_scrolled(preview, editor, window, cx);
                }
                cx.emit(event.clone())
            },
        );
        Self {
            buffer,
            editor,
            preview: None,
            preview_focus_handle: cx.focus_handle(),
            mode,
            workspace: WeakEntity::new_invalid(),
            _preview_subscription: None,
            _subscriptions: vec![editor_subscription],
        }
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn buffer(&self) -> &Entity<Buffer> {
        &self.buffer
    }

    pub fn preview(&self) -> Option<&Entity<P::Preview>> {
        self.preview.as_ref()
    }

    pub fn mode(&self) -> ViewMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        cx.set_global(LastMode::<P> {
            mode,
            _kind: PhantomData,
        });
        if self.mode == mode {
            return;
        }
        let had_focus = self.editor.focus_handle(cx).contains_focused(window, cx)
            || self.rendered_focus_handle(cx).contains_focused(window, cx);
        self.mode = mode;
        if let Some(preview) = &self.preview {
            P::set_preview_hidden(preview, mode == ViewMode::Text, window, cx);
        }
        if had_focus {
            let focus_handle = self.focus_handle(cx);
            window.focus(&focus_handle, cx);
        }
        self.after_mode_change(window, cx);
        cx.notify();
    }

    /// Builds the preview the first time the mode shows it, and refreshes the toolbar: items such
    /// as the search bar take what they work on from the item when it becomes active, and what the
    /// tab searches depends on the mode.
    fn after_mode_change(&self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let item = cx.entity();
        // Deferred: building the preview needs the workspace, which may be in use now, and the
        // toolbar items read this view, which is.
        window.defer(cx, move |window, cx| {
            if item.read(cx).mode != ViewMode::Text {
                workspace.update(cx, |workspace, cx| {
                    item.update(cx, |this, cx| {
                        if this.preview.is_some() {
                            return;
                        }
                        this.ensure_preview(workspace, window, cx);
                        // Without a preview, focus went to the placeholder that stands in for it.
                        if this.preview_focus_handle.is_focused(window) {
                            let focus_handle = this.focus_handle(cx);
                            window.focus(&focus_handle, cx);
                        }
                    })
                });
            }

            let Some(pane) = workspace.read(cx).pane_for(&item) else {
                return;
            };
            let pane = pane.read(cx);
            if pane
                .active_item()
                .is_none_or(|active_item| active_item.item_id() != item.item_id())
            {
                return;
            }
            let toolbar = pane.toolbar().clone();
            toolbar.update(cx, |toolbar, cx| {
                toolbar.set_active_item(Some(&item), window, cx)
            });
        });
    }

    fn rendered_focus_handle(&self, cx: &App) -> FocusHandle {
        self.preview
            .as_ref()
            .and_then(|preview| P::preview_focus_handle(preview, cx))
            .unwrap_or_else(|| self.preview_focus_handle.clone())
    }

    fn ensure_preview(
        &mut self,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.preview.is_some() {
            return;
        }
        let preview = P::new_preview(
            self.buffer.clone(),
            self.editor.clone(),
            workspace,
            window,
            cx,
        );
        self._preview_subscription = Some(cx.subscribe_in(
            &preview,
            window,
            |this, _, request: &PreviewRequest, window, cx| match request {
                PreviewRequest::ShowText => this.set_mode(ViewMode::Text, window, cx),
            },
        ));
        self.preview = Some(preview);
        cx.notify();
    }
}

impl<P: FilePreview> ProjectItem for FilePreviewView<P> {
    type Item = PreviewFile<P>;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<PreviewFile<P>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let buffer = item.read(cx).buffer.clone();
        Self::new(project, buffer, window, cx)
    }
}

/// The tab has no rows of its own: its editor is stored as an `Editor` item under the tab's id,
/// so the file, unsaved text, selections, scroll position and folds come back the same way they
/// do for a plain editor tab.
impl<P: FilePreview> SerializableItem for FilePreviewView<P> {
    fn serialized_item_kind() -> &'static str {
        P::SERIALIZED_KIND
    }

    fn deserialize(
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let restore_editor =
            Editor::deserialize(project, workspace, workspace_id, item_id, window, cx);
        window.spawn(cx, async move |cx| {
            let editor = restore_editor.await?;
            cx.update(|window, cx| {
                let buffer = editor
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .as_singleton()
                    .context("Restored editor has no single buffer")?;
                let mode = Self::mode_for_new_view(cx);
                Ok(cx.new(|cx| Self::with_editor(buffer, editor, mode, window, cx)))
            })?
        })
    }

    // The tab's rows are the editor's, which `Editor::cleanup` removes.
    fn cleanup(
        _workspace_id: WorkspaceId,
        _alive_items: Vec<ItemId>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Task<Result<()>> {
        Task::ready(Ok(()))
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        closing: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        // `None` from the editor (a dirty buffer while closing, without restoring unsaved
        // buffers) has to reach the workspace, which then asks to save the file.
        self.editor.update(cx, |editor, cx| {
            editor.serialize(workspace, item_id, closing, cx)
        })
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        matches!(
            event,
            EditorEvent::Saved
                | EditorEvent::DirtyChanged
                | EditorEvent::BufferEdited
                | EditorEvent::FileHandleChanged
        )
    }

    fn also_serialized_as() -> &'static [&'static str] {
        &[EDITOR_SERIALIZED_KIND]
    }
}

/// `Editor::serialized_item_kind()`, which isn't a `const fn`.
const EDITOR_SERIALIZED_KIND: &str = "Editor";

impl<P: FilePreview> EventEmitter<EditorEvent> for FilePreviewView<P> {}

impl<P: FilePreview> Focusable for FilePreviewView<P> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.mode {
            ViewMode::Text | ViewMode::Split => self.editor.focus_handle(cx),
            ViewMode::Rendered => self.rendered_focus_handle(cx),
        }
    }
}

impl<P: FilePreview> Render for FilePreviewView<P> {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A column, so a preview that fills its parent with `flex_1` gets a bounded height and
        // scrolls within it instead of growing with its content.
        let rendered = v_flex()
            .id("file-preview-rendered")
            .track_focus(&self.preview_focus_handle)
            .size_full()
            .children(self.preview.clone());

        // `min_h_0` lets the tab shrink to the room the pane's toolbar leaves: by default a
        // flex item can't get shorter than its content, which the halves of Split make tall.
        h_flex()
            .key_context("FilePreviewView")
            .size_full()
            .min_h_0()
            .on_action(cx.listener(|this, _: &ShowText, window, cx| {
                this.set_mode(ViewMode::Text, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowSplit, window, cx| {
                this.set_mode(ViewMode::Split, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowRendered, window, cx| {
                this.set_mode(ViewMode::Rendered, window, cx)
            }))
            .on_action(cx.listener(|this, _: &P::OpenPreview, window, cx| {
                this.set_mode(ViewMode::Rendered, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &P::OpenPreviewToTheSide, window, cx| {
                    this.set_mode(ViewMode::Split, window, cx)
                }),
            )
            .map(|this| match self.mode {
                ViewMode::Text => this.child(self.editor.clone()),
                ViewMode::Rendered => this.child(rendered),
                // `min_w_0` keeps the halves equal: without it a half can't shrink below its
                // content, so wide content (long lines, tables) widens its side.
                ViewMode::Split => this
                    .child(div().flex_1().min_w_0().h_full().child(self.editor.clone()))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .border_l_1()
                            .border_color(cx.theme().colors().border)
                            .child(rendered),
                    ),
            })
    }
}

impl<P: FilePreview> Item for FilePreviewView<P> {
    type Event = EditorEvent;

    fn tab_content(&self, params: TabContentParams, window: &Window, cx: &App) -> AnyElement {
        self.editor.read(cx).tab_content(params, window, cx)
    }

    fn tab_content_text(&self, detail: usize, cx: &App) -> SharedString {
        self.editor.read(cx).tab_content_text(detail, cx)
    }

    fn suggested_filename(&self, cx: &App) -> SharedString {
        self.editor.read(cx).suggested_filename(cx)
    }

    fn tab_icon(&self, window: &Window, cx: &App) -> Option<Icon> {
        self.editor.read(cx).tab_icon(window, cx)
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        self.editor.read(cx).tab_tooltip_text(cx)
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        <Editor as Item>::to_item_events(event, f)
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor
            .update(cx, |editor, cx| editor.navigate(data, window, cx))
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some(P::TELEMETRY_EVENT)
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.read(cx).for_each_project_item(cx, f)
    }

    fn buffer_kind(&self, cx: &App) -> ItemBufferKind {
        self.editor.read(cx).buffer_kind(cx)
    }

    fn set_nav_history(
        &mut self,
        history: ItemNavHistory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            Item::set_nav_history(editor, history, window, cx)
        });
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let editor_clone = self.editor.update(cx, |editor, cx| {
            editor.clone_on_split(workspace_id, window, cx)
        });
        let buffer = self.buffer.clone();
        let mode = self.mode;
        cx.spawn_in(window, async move |_, cx| {
            let editor = editor_clone.await?;
            cx.update(|window, cx| cx.new(|cx| Self::with_editor(buffer, editor, mode, window, cx)))
                .ok()
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).is_dirty(cx)
    }

    fn capability(&self, cx: &App) -> language::Capability {
        self.editor.read(cx).capability(cx)
    }

    fn read_only_toggle_buffer(&self, cx: &App) -> Option<Entity<Buffer>> {
        self.editor.read(cx).read_only_toggle_buffer(cx)
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.editor.read(cx).has_deleted_file(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.editor.read(cx).has_conflict(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.editor.read(cx).can_save(cx)
    }

    fn can_save_as(&self, cx: &App) -> bool {
        self.editor.read(cx).can_save_as(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save(options, project, window, cx))
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.save_as(project, path, window, cx))
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor
            .update(cx, |editor, cx| editor.reload(project, window, cx))
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.clone().into())
        } else if type_id == TypeId::of::<MultiBuffer>() {
            Some(self.editor.read(cx).buffer().clone().into())
        } else {
            None
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        match self.mode {
            ViewMode::Text | ViewMode::Split => Some(Box::new(self.editor.clone())),
            ViewMode::Rendered => self.preview.as_ref().and_then(P::preview_searchable),
        }
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        self.editor.read(cx).breadcrumb_location(cx)
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        self.editor.read(cx).breadcrumbs(cx)
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace = workspace.weak_handle();
        if self.mode != ViewMode::Text {
            self.ensure_preview(workspace, window, cx);
        }
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn pixel_position_of_cursor(&self, cx: &App) -> Option<Point<Pixels>> {
        self.editor.read(cx).pixel_position_of_cursor(cx)
    }

    fn preserve_preview(&self, cx: &App) -> bool {
        self.editor.read(cx).preserve_preview(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use gpui::{Bounds, TestAppContext, canvas, px, size};

    use super::*;

    struct WidePreview {
        bounds: Rc<Cell<Bounds<Pixels>>>,
    }

    impl EventEmitter<PreviewRequest> for WidePreview {}

    impl Render for WidePreview {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let bounds = self.bounds.clone();
            div()
                .relative()
                .size_full()
                .child(div().w(px(3000.)).h(px(10.)))
                .child(
                    canvas(
                        move |new_bounds, _, _| bounds.set(new_bounds),
                        |_, _, _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
        }
    }

    struct Wide;

    impl FilePreview for Wide {
        const SERIALIZED_KIND: &'static str = "WideFileView";
        const TELEMETRY_EVENT: &'static str = "wide file view: open";

        type Preview = WidePreview;
        type OpenPreview = ShowRendered;
        type OpenPreviewToTheSide = ShowSplit;

        fn is_preview_path(_: &Path, _: &Project, _: &App) -> bool {
            false
        }

        fn initial_mode(_: &App) -> ViewMode {
            ViewMode::Split
        }

        fn new_preview(
            _: Entity<Buffer>,
            _: Entity<Editor>,
            _: &Workspace,
            _: &mut Window,
            _: &mut App,
        ) -> Entity<WidePreview> {
            unreachable!("the test sets the preview itself")
        }
    }

    #[test]
    fn test_editor_serialized_kind_is_current() {
        assert_eq!(
            EDITOR_SERIALIZED_KIND,
            <Editor as SerializableItem>::serialized_item_kind()
        );
    }

    #[gpui::test]
    fn test_split_halves_stay_equal_with_wide_preview(cx: &mut TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
        });
        let preview_bounds = Rc::new(Cell::new(Bounds::default()));
        let (_, cx) = cx.add_window_view(|window, cx| {
            let buffer = cx.new(|cx| Buffer::local("text", cx));
            let editor = cx.new(|cx| Editor::for_buffer(buffer.clone(), None, window, cx));
            let mut view =
                FilePreviewView::<Wide>::with_editor(buffer, editor, ViewMode::Split, window, cx);
            view.preview = Some(cx.new(|_| WidePreview {
                bounds: preview_bounds.clone(),
            }));
            view
        });
        cx.simulate_resize(size(px(1000.), px(600.)));
        cx.run_until_parked();

        // Within a pixel: the divider's border comes out of the preview's half.
        let bounds = preview_bounds.get();
        assert!((bounds.size.width - px(500.)).abs() <= px(1.), "{bounds:?}");
        assert_eq!(bounds.right(), px(1000.), "{bounds:?}");
    }
}
