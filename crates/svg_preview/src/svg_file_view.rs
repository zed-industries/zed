use std::path::Path;

use editor::Editor;
use file_preview::{FilePreview, FilePreviewView, ViewMode};
use gpui::{App, AppContext as _, Entity, Window};
use language::Buffer;
use project::Project;
use workspace::Workspace;

use crate::svg_preview_view::{SvgImage, SvgPreviewView};
use crate::{OpenPreview, OpenPreviewToTheSide};

/// SVG files: the source and the image rendered from it, including unsaved edits.
pub struct SvgPreview;

/// A tab for an SVG file that shows its source, its rendering, or both.
pub type SvgFileView = FilePreviewView<SvgPreview>;

impl FilePreview for SvgPreview {
    const SERIALIZED_KIND: &'static str = "SvgFileView";
    const TELEMETRY_EVENT: &'static str = "svg file view: open";

    type Preview = SvgImage;
    type OpenPreview = OpenPreview;
    type OpenPreviewToTheSide = OpenPreviewToTheSide;

    fn is_preview_path(path: &Path, _project: &Project, _cx: &App) -> bool {
        SvgPreviewView::is_svg_path(path)
    }

    fn initial_mode(_cx: &App) -> ViewMode {
        ViewMode::Split
    }

    fn new_preview(
        buffer: Entity<Buffer>,
        _editor: Entity<Editor>,
        _workspace: &Workspace,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<SvgImage> {
        cx.new(|cx| SvgImage::new(Some(buffer), window, cx))
    }

    fn set_preview_hidden(
        preview: &Entity<SvgImage>,
        hidden: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        preview.update(cx, |image, cx| image.set_hidden(hidden, window, cx));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::time::Duration;

    use editor::Editor;
    use file_preview::ViewMode;
    use fs::{FakeFs, Fs as _};
    use gpui::{
        App, AppContext as _, BorrowAppContext as _, Context, Entity, EventEmitter, IntoElement,
        Render, TestAppContext, Window, WindowHandle,
    };
    use project::project_settings::ProjectSettings;
    use project::{Project, ProjectPath};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use util::rel_path::rel_path;
    use workspace::item::ItemHandle;
    use workspace::{
        AppState, CloseActiveItem, MultiWorkspace, SaveIntent, ToolbarItemEvent,
        ToolbarItemLocation, ToolbarItemView, Workspace, WorkspaceId,
    };

    use super::SvgFileView;
    use workspace::item::{Item as _, SerializableItem as _};

    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"/>"#;

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            editor::init(cx);
            crate::init(cx);
            state
        })
    }

    async fn svg_workspace(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeFs>,
        Entity<Project>,
        Entity<Workspace>,
        WindowHandle<MultiWorkspace>,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ "a.svg": SVG, "B.SVG": SVG, "main.rs": "fn main() {}\n" }),
        )
        .await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        (fs, project, workspace, multi_workspace)
    }

    fn project_path(project: &Entity<Project>, path: &str, cx: &App) -> ProjectPath {
        let worktree_id = project.read(cx).worktrees(cx).next().unwrap().read(cx).id();
        ProjectPath {
            worktree_id,
            path: rel_path(path).into(),
        }
    }

    async fn open(
        cx: &mut TestAppContext,
        project: &Entity<Project>,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        path: &str,
    ) -> Box<dyn ItemHandle> {
        let open = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path(project_path(project, path, cx), None, true, window, cx)
                })
            })
            .unwrap();
        let item = open.await.unwrap();
        cx.run_until_parked();
        item
    }

    #[gpui::test]
    async fn test_svg_opens_in_svg_file_view(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.svg").await;
        assert!(item.downcast::<SvgFileView>().is_some());
        cx.update(|cx| assert!(item.act_as::<Editor>(cx).is_some()));
    }

    #[gpui::test]
    async fn test_uppercase_svg_extension(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "B.SVG").await;
        assert!(item.downcast::<SvgFileView>().is_some());
    }

    #[gpui::test]
    async fn test_other_files_open_in_editor(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "main.rs").await;
        assert!(item.downcast::<Editor>().is_some());
        assert!(item.downcast::<SvgFileView>().is_none());
    }

    #[gpui::test]
    async fn test_reopen_activates_existing_tab(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let first = open(cx, &project, &multi_workspace, "a.svg").await;
        let second = open(cx, &project, &multi_workspace, "a.svg").await;
        assert_eq!(first.item_id(), second.item_id());
        cx.update(|cx| {
            assert_eq!(workspace.read(cx).active_pane().read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_save_through_view(cx: &mut TestAppContext) {
        let (fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.svg").await;
        let view = item.downcast::<SvgFileView>().unwrap();
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("<!-- x -->", window, cx));
            })
            .unwrap();
        cx.update(|cx| assert!(item.is_dirty(cx)));

        let save = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.save_active_item(SaveIntent::Save, window, cx)
                })
            })
            .unwrap();
        save.await.unwrap();
        cx.run_until_parked();

        cx.update(|cx| assert!(!item.is_dirty(cx)));
        let saved = fs.load(Path::new(path!("/project/a.svg"))).await.unwrap();
        assert!(saved.contains("<!-- x -->"));
    }

    async fn open_view(
        cx: &mut TestAppContext,
        project: &Entity<Project>,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        path: &str,
    ) -> Entity<SvgFileView> {
        open(cx, project, multi_workspace, path)
            .await
            .downcast::<SvgFileView>()
            .unwrap()
    }

    fn set_mode(
        view: &Entity<SvgFileView>,
        mode: ViewMode,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) {
        multi_workspace
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.set_mode(mode, window, cx))
            })
            .unwrap();
        cx.run_until_parked();
    }

    fn mode(view: &Entity<SvgFileView>, cx: &TestAppContext) -> ViewMode {
        cx.read(|cx| view.read(cx).mode())
    }

    #[gpui::test]
    async fn test_default_mode_is_split(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        assert_eq!(mode(&view, cx), ViewMode::Split);
    }

    #[gpui::test]
    async fn test_mode_is_remembered_for_new_views(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let first = open_view(cx, &project, &multi_workspace, "a.svg").await;
        set_mode(&first, ViewMode::Text, &multi_workspace, cx);

        let second = open_view(cx, &project, &multi_workspace, "B.SVG").await;
        assert_eq!(mode(&second, cx), ViewMode::Text);

        set_mode(&second, ViewMode::Rendered, &multi_workspace, cx);
        assert_eq!(mode(&first, cx), ViewMode::Text);
    }

    #[gpui::test]
    async fn test_switching_modes_keeps_unsaved_text(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        let editor = cx.read(|cx| view.read(cx).editor().clone());
        multi_workspace
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.insert("<!-- x -->", window, cx))
            })
            .unwrap();
        let (text_before, cursor_before) = cx.read(|cx| {
            let editor = editor.read(cx);
            (editor.text(cx), editor.selections.newest_anchor().head())
        });

        set_mode(&view, ViewMode::Rendered, &multi_workspace, cx);
        set_mode(&view, ViewMode::Text, &multi_workspace, cx);

        cx.read(|cx| {
            let editor = editor.read(cx);
            assert_eq!(editor.text(cx), text_before);
            assert_eq!(editor.selections.newest_anchor().head(), cursor_before);
            assert!(view.read(cx).is_dirty(cx));
        });
    }

    #[gpui::test]
    async fn test_actions_switch_mode(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;

        cx.dispatch_action(multi_workspace.into(), file_preview::ShowRendered);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Rendered);

        cx.dispatch_action(multi_workspace.into(), file_preview::ShowText);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Text);

        cx.dispatch_action(multi_workspace.into(), crate::OpenPreviewToTheSide);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Split);

        cx.dispatch_action(multi_workspace.into(), crate::OpenPreview);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Rendered);

        cx.dispatch_action(multi_workspace.into(), file_preview::ShowSplit);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Split);
    }

    #[gpui::test]
    async fn test_not_searchable_in_rendered(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.svg").await;
        let view = item.downcast::<SvgFileView>().unwrap();

        set_mode(&view, ViewMode::Text, &multi_workspace, cx);
        cx.update(|cx| assert!(item.to_searchable_item_handle(cx).is_some()));

        set_mode(&view, ViewMode::Rendered, &multi_workspace, cx);
        cx.update(|cx| assert!(item.to_searchable_item_handle(cx).is_none()));
    }

    async fn persisted_workspace_id(
        workspace: &Entity<Workspace>,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> WorkspaceId {
        let workspace_id = multi_workspace
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, _| {
                    workspace.set_random_database_id();
                    workspace.database_id().unwrap()
                })
            })
            .unwrap();
        // Item rows reference the workspace row, so it has to be written first.
        let flush = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.flush_all_serialization(window, cx)
            })
            .unwrap();
        for task in flush {
            task.await;
        }
        workspace_id
    }

    async fn serialize_and_restore(
        view: &Entity<SvgFileView>,
        closing: bool,
        project: &Entity<Project>,
        workspace: &Entity<Workspace>,
        workspace_id: WorkspaceId,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        cx: &mut TestAppContext,
    ) -> Entity<SvgFileView> {
        let item_id = view.entity_id().as_u64();
        let serialize = multi_workspace
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    view.update(cx, |view, cx| {
                        view.serialize(workspace, item_id, closing, cx)
                    })
                    .unwrap()
                })
            })
            .unwrap();
        serialize.await.unwrap();

        let deserialize = multi_workspace
            .update(cx, |_, window, cx| {
                SvgFileView::deserialize(
                    project.clone(),
                    workspace.downgrade(),
                    workspace_id,
                    item_id,
                    window,
                    cx,
                )
            })
            .unwrap();
        let restored = deserialize.await.unwrap();
        cx.run_until_parked();
        restored
    }

    #[gpui::test]
    async fn test_serialize_roundtrip(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        let workspace_id = persisted_workspace_id(&workspace, &multi_workspace, cx).await;

        let restored = serialize_and_restore(
            &view,
            false,
            &project,
            &workspace,
            workspace_id,
            &multi_workspace,
            cx,
        )
        .await;

        cx.update(|cx| {
            assert_eq!(
                restored.read(cx).active_project_path(cx),
                Some(project_path(&project, "a.svg", cx))
            );
            assert_eq!(restored.read(cx).mode(), ViewMode::Split);
            assert!(!restored.read(cx).is_dirty(cx));
        });
    }

    #[gpui::test]
    async fn test_hot_exit_restores_unsaved_text(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        let workspace_id = persisted_workspace_id(&workspace, &multi_workspace, cx).await;
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("<!-- x -->", window, cx));
            })
            .unwrap();
        let unsaved_text = cx.read(|cx| view.read(cx).editor().read(cx).text(cx));

        let restored = serialize_and_restore(
            &view,
            true,
            &project,
            &workspace,
            workspace_id,
            &multi_workspace,
            cx,
        )
        .await;

        cx.update(|cx| {
            assert_eq!(restored.read(cx).editor().read(cx).text(cx), unsaved_text);
            assert!(restored.read(cx).is_dirty(cx));
        });
    }

    #[gpui::test]
    async fn test_dirty_view_asks_to_save_without_restoring_unsaved_buffers(
        cx: &mut TestAppContext,
    ) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .session
                        .get_or_insert_default()
                        .restore_unsaved_buffers = Some(false);
                });
            });
            assert!(
                !<ProjectSettings as settings::Settings>::get_global(cx)
                    .session
                    .restore_unsaved_buffers
            );
        });
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("x", window, cx));
                workspace.update(cx, |workspace, cx| {
                    workspace.set_random_database_id();
                    let item_id = view.entity_id().as_u64();
                    view.update(cx, |view, cx| {
                        assert!(view.serialize(workspace, item_id, true, cx).is_none());
                        assert!(view.serialize(workspace, item_id, false, cx).is_some());
                    });
                });
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_split_clones_view(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        set_mode(&view, ViewMode::Rendered, &multi_workspace, cx);

        let split = multi_workspace
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    let pane = workspace.active_pane().clone();
                    workspace.split_and_clone(pane, workspace::SplitDirection::Right, window, cx)
                })
            })
            .unwrap();
        let new_pane = split.await.unwrap();
        cx.run_until_parked();

        cx.update(|cx| {
            let clone = new_pane
                .read(cx)
                .active_item()
                .and_then(|item| item.downcast::<SvgFileView>())
                .unwrap();
            assert_ne!(clone.entity_id(), view.entity_id());
            assert_eq!(clone.read(cx).mode(), ViewMode::Rendered);
            assert_eq!(
                clone.read(cx).buffer().entity_id(),
                view.read(cx).buffer().entity_id()
            );
            assert!(clone.read(cx).preview().is_some());
        });
    }

    #[gpui::test]
    async fn test_close_dirty_asks_to_save(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.svg").await;
        let view = item.downcast::<SvgFileView>().unwrap();
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("x", window, cx));
                let pane = workspace.read(cx).active_pane().clone();
                pane.update(cx, |pane, cx| {
                    pane.close_active_item(&CloseActiveItem::default(), window, cx)
                })
                .detach();
            })
            .unwrap();
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
    }

    fn preview_rendered_ok(view: &Entity<SvgFileView>, cx: &TestAppContext) -> Option<bool> {
        cx.read(|cx| {
            let image = view.read(cx).preview()?.read(cx);
            image.current().map(|current| current.is_ok())
        })
    }

    #[gpui::test]
    async fn test_rendering_waits_until_a_mode_shows_it(cx: &mut TestAppContext) {
        let (_fs, project, _workspace, multi_workspace) = svg_workspace(cx).await;
        let first = open_view(cx, &project, &multi_workspace, "a.svg").await;
        set_mode(&first, ViewMode::Text, &multi_workspace, cx);

        let view = open_view(cx, &project, &multi_workspace, "B.SVG").await;
        assert_eq!(mode(&view, cx), ViewMode::Text);
        cx.read(|cx| assert!(view.read(cx).preview().is_none()));

        set_mode(&view, ViewMode::Split, &multi_workspace, cx);
        assert_eq!(preview_rendered_ok(&view, cx), Some(true));

        set_mode(&view, ViewMode::Text, &multi_workspace, cx);
        let editor = cx.read(|cx| view.read(cx).editor().clone());
        multi_workspace
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.set_text("not svg", window, cx))
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(
            preview_rendered_ok(&view, cx),
            Some(true),
            "a hidden rendering isn't updated"
        );

        set_mode(&view, ViewMode::Rendered, &multi_workspace, cx);
        assert_eq!(preview_rendered_ok(&view, cx), Some(false));
    }

    /// Records whether the pane's active item could be searched, the last time the toolbar
    /// told its items about it.
    struct SearchableRecorder(Rc<Cell<Option<bool>>>);

    impl EventEmitter<ToolbarItemEvent> for SearchableRecorder {}

    impl Render for SearchableRecorder {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            gpui::Empty
        }
    }

    impl ToolbarItemView for SearchableRecorder {
        fn set_active_pane_item(
            &mut self,
            item: Option<&dyn ItemHandle>,
            _: &mut Window,
            cx: &mut Context<Self>,
        ) -> ToolbarItemLocation {
            self.0
                .set(item.map(|item| item.to_searchable_item_handle(cx).is_some()));
            ToolbarItemLocation::Hidden
        }
    }

    #[gpui::test]
    async fn test_toolbar_searches_what_the_mode_shows(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(cx).await;
        let searchable = Rc::new(Cell::new(None));
        multi_workspace
            .update(cx, |_, window, cx| {
                let recorder = cx.new(|_| SearchableRecorder(searchable.clone()));
                let toolbar = workspace.read(cx).active_pane().read(cx).toolbar().clone();
                toolbar.update(cx, |toolbar, cx| toolbar.add_item(recorder, window, cx));
            })
            .unwrap();
        let view = open_view(cx, &project, &multi_workspace, "a.svg").await;
        assert_eq!(searchable.get(), Some(true), "Split searches the editor");

        set_mode(&view, ViewMode::Rendered, &multi_workspace, cx);
        assert_eq!(
            searchable.get(),
            Some(false),
            "an SVG image can't be searched"
        );

        set_mode(&view, ViewMode::Text, &multi_workspace, cx);
        assert_eq!(searchable.get(), Some(true), "Text searches the editor");
    }
}
