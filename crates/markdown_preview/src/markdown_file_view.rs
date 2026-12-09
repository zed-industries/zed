use std::path::Path;

use editor::Editor;
use file_preview::{FilePreview, FilePreviewView, ViewMode};
use gpui::{App, Entity, FocusHandle, Focusable as _, Window};
use language::Buffer;
use project::Project;
use settings::Settings as _;
use workspace::Workspace;
use workspace::searchable::SearchableItemHandle;

use crate::markdown_preview_settings::MarkdownPreviewSettings;
use crate::markdown_preview_view::{MarkdownPreviewMode, MarkdownPreviewView};
use crate::{OpenPreview, OpenPreviewToTheSide};

/// Markdown files: the source and the rendered document, including unsaved edits.
pub struct MarkdownPreview;

/// A tab for a Markdown file that shows its source, its rendering, or both.
pub type MarkdownFileView = FilePreviewView<MarkdownPreview>;

impl FilePreview for MarkdownPreview {
    const SERIALIZED_KIND: &'static str = "MarkdownFileView";
    const TELEMETRY_EVENT: &'static str = "markdown file view: open";

    type Preview = MarkdownPreviewView;
    type OpenPreview = OpenPreview;
    type OpenPreviewToTheSide = OpenPreviewToTheSide;

    fn is_preview_path(path: &Path, project: &Project, _cx: &App) -> bool {
        MarkdownPreviewView::is_markdown_path(path, project.languages())
    }

    fn initial_mode(cx: &App) -> ViewMode {
        if MarkdownPreviewSettings::get_global(cx).open_markdown_files_in_preview {
            ViewMode::Rendered
        } else {
            ViewMode::Text
        }
    }

    fn new_preview(
        _buffer: Entity<Buffer>,
        editor: Entity<Editor>,
        workspace: &Workspace,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<MarkdownPreviewView> {
        let language_registry = workspace.project().read(cx).languages().clone();
        MarkdownPreviewView::new(
            MarkdownPreviewMode::Embedded,
            editor,
            workspace.weak_handle(),
            language_registry,
            window,
            cx,
        )
    }

    fn preview_focus_handle(
        preview: &Entity<MarkdownPreviewView>,
        cx: &App,
    ) -> Option<FocusHandle> {
        Some(preview.focus_handle(cx))
    }

    fn preview_searchable(
        preview: &Entity<MarkdownPreviewView>,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(preview.clone()))
    }

    fn set_preview_hidden(
        preview: &Entity<MarkdownPreviewView>,
        hidden: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        preview.update(cx, |preview, cx| preview.set_hidden(hidden, window, cx));
    }

    fn editor_scrolled(
        preview: &Entity<MarkdownPreviewView>,
        editor: &Entity<Editor>,
        _window: &mut Window,
        cx: &mut App,
    ) {
        preview.update(cx, |preview, cx| {
            preview.sync_to_editor_scroll_position(editor, cx)
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use editor::Editor;
    use file_preview::ViewMode;
    use fs::FakeFs;
    use gpui::{
        App, AppContext as _, BorrowAppContext as _, Context, Entity, EventEmitter, Focusable as _,
        IntoElement, Render, Styled as _, TestAppContext, Window, WindowHandle, div, point, px,
    };
    use language::Point;
    use project::{Project, ProjectPath};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use util::rel_path::rel_path;
    use workspace::item::{Item as _, ItemHandle, SerializableItem as _};
    use workspace::{
        AppState, MultiWorkspace, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
        Workspace, WorkspaceId,
    };

    use super::MarkdownFileView;

    fn document() -> String {
        (0..80)
            .map(|index| format!("Paragraph {index}\n\n"))
            .collect()
    }

    fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
        cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            editor::init(cx);
            crate::init(cx);
            state
        })
    }

    async fn markdown_workspace(
        cx: &mut TestAppContext,
    ) -> (
        Entity<Project>,
        Entity<Workspace>,
        WindowHandle<MultiWorkspace>,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ "a.md": document(), "b.md": "# B\n", "main.rs": "fn main() {}\n" }),
        )
        .await;
        let project = Project::test(fs, [path!("/project").as_ref()], cx).await;
        project.read_with(cx, |project, _| {
            project.languages().add(Arc::new(language::Language::new(
                language::LanguageConfig {
                    name: "Markdown".into(),
                    matcher: Arc::new(language::LanguageMatcher {
                        path_suffixes: vec!["md".into()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                None,
            )))
        });
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .unwrap();
        (project, workspace, multi_workspace)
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

    async fn open_view(
        cx: &mut TestAppContext,
        project: &Entity<Project>,
        multi_workspace: &WindowHandle<MultiWorkspace>,
        path: &str,
    ) -> Entity<MarkdownFileView> {
        open(cx, project, multi_workspace, path)
            .await
            .downcast::<MarkdownFileView>()
            .unwrap()
    }

    #[gpui::test]
    async fn test_hidden_rendering_catches_up_when_shown(cx: &mut TestAppContext) {
        let (project, _workspace, multi_workspace) = markdown_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "b.md").await;
        let set_mode = |mode, cx: &mut TestAppContext| {
            multi_workspace
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.set_mode(mode, window, cx))
                })
                .unwrap();
            cx.run_until_parked();
        };
        let rendered_source = |cx: &TestAppContext| {
            cx.read(|cx| {
                view.read(cx)
                    .preview()
                    .unwrap()
                    .read(cx)
                    .rendered_source(cx)
            })
        };

        set_mode(ViewMode::Rendered, cx);
        assert_eq!(rendered_source(cx), "# B\n");

        set_mode(ViewMode::Text, cx);
        let editor = cx.read(|cx| view.read(cx).editor().clone());
        multi_workspace
            .update(cx, |_, window, cx| {
                editor.update(cx, |editor, cx| editor.set_text("# C\n", window, cx))
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(
            rendered_source(cx),
            "# B\n",
            "a hidden rendering isn't parsed"
        );

        set_mode(ViewMode::Rendered, cx);
        assert_eq!(rendered_source(cx), "# C\n");
    }

    fn set_open_in_preview(enabled: bool, cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .markdown_preview
                        .get_or_insert_default()
                        .open_markdown_files_in_preview = Some(enabled);
                });
            });
        });
    }

    fn mode(view: &Entity<MarkdownFileView>, cx: &TestAppContext) -> ViewMode {
        cx.read(|cx| view.read(cx).mode())
    }

    #[gpui::test]
    async fn test_markdown_opens_in_file_view_as_text(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.md").await;
        let view = item.downcast::<MarkdownFileView>().unwrap();
        assert_eq!(mode(&view, cx), ViewMode::Text);
        cx.update(|cx| {
            assert!(item.act_as::<Editor>(cx).is_some());
            assert!(view.read(cx).preview().is_none(), "Text needs no rendering");
        });

        let other = open(cx, &project, &multi_workspace, "main.rs").await;
        assert!(other.downcast::<Editor>().is_some());
        cx.update(|cx| {
            assert_eq!(workspace.read(cx).active_pane().read(cx).items_len(), 2);
        });
    }

    #[gpui::test]
    async fn test_opens_rendered_when_markdown_opens_in_preview(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx).await;
        set_open_in_preview(true, cx);
        let view = open_view(cx, &project, &multi_workspace, "a.md").await;
        assert_eq!(mode(&view, cx), ViewMode::Rendered);
        // The file view replaces the standalone preview, so there's no second tab for it.
        cx.update(|cx| {
            assert_eq!(workspace.read(cx).active_pane().read(cx).items_len(), 1);
        });
    }

    #[gpui::test]
    async fn test_close_and_return_to_editor_shows_text(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.md").await;

        cx.dispatch_action(multi_workspace.into(), file_preview::ShowRendered);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Rendered);

        cx.dispatch_action(multi_workspace.into(), crate::CloseAndReturnToEditor);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Text);
        multi_workspace
            .update(cx, |_, window, cx| {
                assert_eq!(workspace.read(cx).active_pane().read(cx).items_len(), 1);
                let editor = view.read(cx).editor().clone();
                assert!(editor.focus_handle(cx).contains_focused(window, cx));
            })
            .unwrap();
    }

    #[gpui::test]
    async fn test_preview_actions_switch_mode(cx: &mut TestAppContext) {
        let (project, _workspace, multi_workspace) = markdown_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.md").await;

        cx.dispatch_action(multi_workspace.into(), crate::OpenPreviewToTheSide);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Split);
        cx.read(|cx| assert!(view.read(cx).preview().is_some()));

        cx.dispatch_action(multi_workspace.into(), crate::OpenPreview);
        cx.run_until_parked();
        assert_eq!(mode(&view, cx), ViewMode::Rendered);
    }

    #[gpui::test]
    async fn test_search_targets_visible_content(cx: &mut TestAppContext) {
        let (project, _workspace, multi_workspace) = markdown_workspace(cx).await;
        let item = open(cx, &project, &multi_workspace, "a.md").await;
        let view = item.downcast::<MarkdownFileView>().unwrap();
        for mode in [ViewMode::Text, ViewMode::Split, ViewMode::Rendered] {
            multi_workspace
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.set_mode(mode, window, cx))
                })
                .unwrap();
            cx.run_until_parked();
            cx.update(|cx| {
                let view = view.read(cx);
                let expected_id = match mode {
                    ViewMode::Text | ViewMode::Split => view.editor().entity_id(),
                    ViewMode::Rendered => view.preview().unwrap().entity_id(),
                };
                let searchable = item.to_searchable_item_handle(cx).unwrap();
                assert_eq!(searchable.item_id(), expected_id, "{mode:?}");
            });
        }
    }

    #[gpui::test]
    async fn test_split_scrolls_preview_with_editor(cx: &mut TestAppContext) {
        let (project, _workspace, multi_workspace) = markdown_workspace(cx).await;
        let view = open_view(cx, &project, &multi_workspace, "a.md").await;
        multi_workspace
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.set_mode(ViewMode::Split, window, cx))
            })
            .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_millis(250));
        cx.run_until_parked();
        let preview = cx.read(|cx| view.read(cx).preview().unwrap().clone());
        assert_eq!(cx.read(|cx| preview.read(cx).scroll_offset().y), px(0.));

        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    editor.set_scroll_position(point(0., 80.), window, cx);
                });
            })
            .unwrap();
        cx.run_until_parked();
        // The preview applies the scroll while painting, so it shows in the next frame.
        multi_workspace
            .update(cx, |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        assert!(cx.read(|cx| preview.read(cx).scroll_offset().y) < px(0.));
    }

    /// A toolbar row as tall as the ones the pane shows above an item in the app.
    struct ToolbarRow;

    impl EventEmitter<ToolbarItemEvent> for ToolbarRow {}

    impl Render for ToolbarRow {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().h(px(40.))
        }
    }

    impl ToolbarItemView for ToolbarRow {
        fn set_active_pane_item(
            &mut self,
            _: Option<&dyn ItemHandle>,
            _: &mut Window,
            _: &mut Context<Self>,
        ) -> ToolbarItemLocation {
            ToolbarItemLocation::PrimaryLeft
        }
    }

    #[gpui::test]
    async fn test_rendering_fits_below_the_toolbar(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx).await;
        multi_workspace
            .update(cx, |_, window, cx| {
                let row = cx.new(|_| ToolbarRow);
                let toolbar = workspace.read(cx).active_pane().read(cx).toolbar().clone();
                toolbar.update(cx, |toolbar, cx| toolbar.add_item(row, window, cx));
            })
            .unwrap();
        let view = open_view(cx, &project, &multi_workspace, "a.md").await;
        let editor_bottom = cx.read(|cx| {
            let editor = view.read(cx).editor().read(cx);
            editor.last_bounds().unwrap().bottom()
        });

        for mode in [ViewMode::Split, ViewMode::Rendered] {
            multi_workspace
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| view.set_mode(mode, window, cx))
                })
                .unwrap();
            cx.run_until_parked();
            let preview = cx.read(|cx| view.read(cx).preview().unwrap().clone());
            let preview_bottom = cx.read(|cx| preview.read(cx).scroll_bounds().bottom());
            assert_eq!(preview_bottom, editor_bottom, "{mode:?}");
            if mode == ViewMode::Split {
                let split_editor_bottom = cx.read(|cx| {
                    let editor = view.read(cx).editor().read(cx);
                    editor.last_bounds().unwrap().bottom()
                });
                assert_eq!(split_editor_bottom, editor_bottom, "the editor's half");
            }
        }
    }

    #[gpui::test]
    async fn test_hot_exit_restores_unsaved_markdown_and_cursor(cx: &mut TestAppContext) {
        let (project, workspace, multi_workspace) = markdown_workspace(cx).await;
        let workspace_id: WorkspaceId = multi_workspace
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, _| {
                    workspace.set_random_database_id();
                    workspace.database_id().unwrap()
                })
            })
            .unwrap();
        let flush = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.flush_all_serialization(window, cx)
            })
            .unwrap();
        for task in flush {
            task.await;
        }
        let view = open_view(cx, &project, &multi_workspace, "b.md").await;
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| editor.insert("unsaved ", window, cx));
            })
            .unwrap();
        let unsaved_text = cx.read(|cx| view.read(cx).editor().read(cx).text(cx));

        let item_id = view.entity_id().as_u64();
        let serialize = multi_workspace
            .update(cx, |_, _, cx| {
                workspace.update(cx, |workspace, cx| {
                    view.update(cx, |view, cx| view.serialize(workspace, item_id, true, cx))
                        .unwrap()
                })
            })
            .unwrap();
        serialize.await.unwrap();

        // The editor saves its selections on its own, against the row written above.
        let cursor = Point::new(0, 3);
        multi_workspace
            .update(cx, |_, window, cx| {
                let editor = view.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    editor.change_selections(Default::default(), window, cx, |selections| {
                        selections.select_ranges([cursor..cursor])
                    });
                });
            })
            .unwrap();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();

        let deserialize = multi_workspace
            .update(cx, |_, window, cx| {
                MarkdownFileView::deserialize(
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

        cx.update(|cx| {
            assert_eq!(restored.read(cx).editor().read(cx).text(cx), unsaved_text);
            assert!(restored.read(cx).is_dirty(cx));
            let restored_editor = restored.read(cx).editor().clone();
            let restored_cursor = restored_editor.update(cx, |editor, cx| {
                let display_snapshot = editor.display_snapshot(cx);
                editor.selections.newest::<Point>(&display_snapshot).head()
            });
            assert_eq!(restored_cursor, cursor);
        });
    }
}
