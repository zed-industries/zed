//! FileDiffView provides a UI for displaying differences between two buffers.

use anyhow::Result;
use buffer_diff::BufferDiff;
use editor::{
    DiffStyleControls, Editor, EditorEvent, EditorSettings, HiddenUnstagedDiffHunkRenderer,
    MultiBuffer, SplittableEditor,
};
use futures::{FutureExt, select_biased};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    Font, IntoElement, Render, Task, WeakEntity, Window,
};
use language::{Buffer, HighlightedText, Point};
use project::{Project, ProjectPath};
use settings::Settings;
use std::{
    any::{Any, TypeId},
    path::PathBuf,
    pin::pin,
    sync::Arc,
    time::Duration,
};
use ui::{Color, Icon, IconName, SharedString, prelude::*};
use util::paths::PathExt as _;
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace,
    item::{ItemEvent, SaveOptions},
    searchable::SearchableItemHandle,
};

pub struct FileDiffView {
    editor: Entity<SplittableEditor>,
    old_buffer: Entity<Buffer>,
    new_buffer: Entity<Buffer>,
    buffer_changes_tx: watch::Sender<()>,
    _recalculate_diff_task: Task<Result<()>>,
}

const RECALCULATE_DIFF_DEBOUNCE: Duration = Duration::from_millis(250);

impl FileDiffView {
    pub fn old_buffer(&self) -> &Entity<Buffer> {
        &self.old_buffer
    }

    pub fn new_buffer(&self) -> &Entity<Buffer> {
        &self.new_buffer
    }

    #[ztracing::instrument(skip_all)]
    pub fn open(
        old_path: PathBuf,
        new_path: PathBuf,
        target_position: Option<Point>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let project = workspace.update(cx, |workspace, _| workspace.project().clone())?;
            let old_buffer = project
                .update(cx, |project, cx| project.open_local_buffer(&old_path, cx))
                .await?;
            let new_buffer = project
                .update(cx, |project, cx| project.open_local_buffer(&new_path, cx))
                .await?;

            let buffer_diff = build_buffer_diff(&old_buffer, &new_buffer, cx).await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_entity = cx.entity();
                let diff_view = cx.new(|cx| {
                    FileDiffView::new(
                        old_buffer,
                        new_buffer,
                        buffer_diff,
                        project.clone(),
                        workspace_entity,
                        window,
                        cx,
                    )
                });

                let pane = workspace.active_pane();
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(diff_view.clone()), true, true, None, window, cx);
                });

                if let Some(target_position) = target_position {
                    let (new_buffer, rhs_editor) = {
                        let diff_view = diff_view.read(cx);
                        (
                            diff_view.new_buffer.clone(),
                            diff_view.editor.read(cx).rhs_editor().clone(),
                        )
                    };
                    let point = new_buffer
                        .read(cx)
                        .snapshot()
                        .point_from_external_input(target_position.row, target_position.column);
                    rhs_editor.update(cx, |editor, cx| {
                        editor.go_to_singleton_buffer_point(point, window, cx);
                    });
                }

                diff_view
            })
        })
    }

    pub fn open_buffers(
        old_buffer: Entity<Buffer>,
        new_buffer: Entity<Buffer>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        window.spawn(cx, async move |cx| {
            let project = workspace.update(cx, |workspace, _| workspace.project().clone())?;
            let buffer_diff = build_buffer_diff(&old_buffer, &new_buffer, cx).await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_entity = cx.entity();
                let diff_view = cx.new(|cx| {
                    FileDiffView::new(
                        old_buffer,
                        new_buffer,
                        buffer_diff,
                        project.clone(),
                        workspace_entity,
                        window,
                        cx,
                    )
                });

                let pane = workspace.active_pane();
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(diff_view.clone()), true, true, None, window, cx);
                });

                diff_view
            })
        })
    }

    pub fn new(
        old_buffer: Entity<Buffer>,
        new_buffer: Entity<Buffer>,
        diff: Entity<BufferDiff>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::singleton(new_buffer.clone(), cx);
            multibuffer.add_diff(diff.clone(), cx);
            multibuffer
        });
        let editor = cx.new(|cx| {
            let splittable = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace,
                window,
                cx,
            );
            splittable.set_diff_hunk_renderer(Some(Arc::new(HiddenUnstagedDiffHunkRenderer)), cx);
            splittable
        });

        cx.subscribe(&editor, |_, _, event: &EditorEvent, cx| {
            if matches!(
                event,
                EditorEvent::DirtyChanged | EditorEvent::Saved | EditorEvent::TitleChanged
            ) {
                cx.emit(event.clone());
            }
        })
        .detach();

        let include_root = project.read(cx).visible_worktrees(cx).count() > 1;
        let breadcrumb_path = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .snapshot()
                .resolve_file_path(include_root, cx)
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.to_string())
        };
        let old_path = breadcrumb_path(&old_buffer);
        let new_path = breadcrumb_path(&new_buffer);
        editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_breadcrumb_header(format!("{old_path} ↔ {new_path}"));
            });
        });

        let (buffer_changes_tx, mut buffer_changes_rx) = watch::channel(());

        // The buffers' languages may load after the diff was built, e.g. when
        // opening the view on startup via `zed --diff`. Propagate them to the
        // base text buffer, which the split view's left-hand side displays.
        cx.subscribe(&new_buffer, {
            let base_text_buffer = diff.read(cx).base_text_buffer().downgrade();
            move |_, buffer, event, cx| {
                if let language::BufferEvent::LanguageChanged(_) = event {
                    let language = buffer.read(cx).language().cloned();
                    base_text_buffer
                        .update(cx, |base_text_buffer, cx| {
                            base_text_buffer.set_language_async(language, cx);
                        })
                        .ok();
                }
            }
        })
        .detach();

        for buffer in [&old_buffer, &new_buffer] {
            cx.subscribe(buffer, move |this, _, event, _| match event {
                language::BufferEvent::Edited { .. }
                | language::BufferEvent::LanguageChanged(_)
                | language::BufferEvent::Reparsed => {
                    this.buffer_changes_tx.send(()).ok();
                }
                _ => {}
            })
            .detach();
        }

        Self {
            editor,
            buffer_changes_tx,
            old_buffer,
            new_buffer,
            _recalculate_diff_task: cx.spawn(async move |this, cx| {
                while buffer_changes_rx.recv().await.is_ok() {
                    loop {
                        let mut timer = cx
                            .background_executor()
                            .timer(RECALCULATE_DIFF_DEBOUNCE)
                            .fuse();
                        let mut recv = pin!(buffer_changes_rx.recv().fuse());
                        select_biased! {
                            _ = timer => break,
                            _ = recv => continue,
                        }
                    }

                    log::trace!("start recalculating");
                    let (old_snapshot, new_snapshot) = this.update(cx, |this, cx| {
                        (
                            this.old_buffer.read(cx).snapshot(),
                            this.new_buffer.read(cx).snapshot(),
                        )
                    })?;
                    diff.update(cx, |diff, cx| {
                        diff.set_base_text(
                            Some(old_snapshot.text().as_str().into()),
                            new_snapshot.text.clone(),
                            cx,
                        )
                    })
                    .await;
                    log::trace!("finish recalculating");
                }
                Ok(())
            }),
        }
    }
}

#[ztracing::instrument(skip_all)]
pub async fn build_buffer_diff(
    old_buffer: &Entity<Buffer>,
    new_buffer: &Entity<Buffer>,
    cx: &mut AsyncApp,
) -> Result<Entity<BufferDiff>> {
    let old_buffer_snapshot = old_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let new_buffer_snapshot = new_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let language_registry = new_buffer.read_with(cx, |buffer, _| buffer.language_registry());

    let diff = cx.new(|cx| {
        let mut diff = BufferDiff::new(
            &new_buffer_snapshot.text,
            new_buffer_snapshot.language().cloned(),
            language_registry,
            cx,
        );
        diff.set_operations(Arc::new(buffer_diff::RestoreDiffOperations));
        diff
    });

    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            Some(old_buffer_snapshot.text().into()),
            new_buffer_snapshot.text.clone(),
            cx,
        )
    })
    .await;

    Ok(diff)
}

impl EventEmitter<EditorEvent> for FileDiffView {}

impl Focusable for FileDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for FileDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let title_text = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .file()
                .and_then(|file| {
                    Some(
                        file.full_path(cx)
                            .file_name()?
                            .to_string_lossy()
                            .to_string(),
                    )
                })
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.into())
        };
        let old_filename = title_text(&self.old_buffer);
        let new_filename = title_text(&self.new_buffer);

        format!("{old_filename} ↔ {new_filename}").into()
    }

    fn suggested_filename(&self, cx: &App) -> SharedString {
        self.editor.read(cx).rhs_editor().suggested_filename(cx)
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<ui::SharedString> {
        let path = |buffer: &Entity<Buffer>| {
            buffer
                .read(cx)
                .file()
                .map(|file| file.full_path(cx).compact().to_string_lossy().into_owned())
                .unwrap_or_else(|| MultiBuffer::DEFAULT_TITLE.into())
        };
        let old_path = path(&self.old_buffer);
        let new_path = path(&self.new_buffer);

        Some(format!("{old_path} ↔ {new_path}").into())
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Diff View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.deactivated(window, cx);
    }

    fn act_as_type<'a>(
        &'a self,
        type_id: TypeId,
        self_handle: &'a Entity<Self>,
        cx: &'a App,
    ) -> Option<gpui::AnyEntity> {
        if type_id == TypeId::of::<Self>() {
            Some(self_handle.clone().into())
        } else {
            self.editor.act_as_type(type_id, cx)
        }
    }

    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(self.editor.clone()))
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        self.editor.for_each_project_item(cx, f)
    }

    fn active_project_path(&self, cx: &App) -> Option<ProjectPath> {
        self.editor.read(cx).active_project_path(cx)
    }

    fn set_nav_history(
        &mut self,
        nav_history: ItemNavHistory,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, _| {
                editor.set_nav_history(Some(nav_history));
            })
        });
    }

    fn navigate(
        &mut self,
        data: Arc<dyn Any + Send>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor.update(cx, |editor, cx| {
            editor
                .rhs_editor()
                .update(cx, |editor, cx| editor.navigate(data, window, cx))
        })
    }

    fn breadcrumb_location(&self, _: &App) -> ToolbarItemLocation {
        ToolbarItemLocation::PrimaryLeft
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        self.editor.breadcrumbs(cx)
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.added_to_workspace(workspace, window, cx)
            })
        });
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.editor.is_dirty(cx)
    }

    fn has_conflict(&self, cx: &App) -> bool {
        self.editor.has_conflict(cx)
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.editor.has_deleted_file(cx)
    }

    fn capability(&self, cx: &App) -> language::Capability {
        self.editor.capability(cx)
    }

    fn can_save(&self, cx: &App) -> bool {
        self.editor.can_save(cx)
    }

    fn can_save_as(&self, cx: &App) -> bool {
        self.editor.can_save_as(cx)
    }

    fn save(
        &mut self,
        options: SaveOptions,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.save(options, project, window, cx)
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: ProjectPath,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.save_as(project, path, window, cx)
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.editor.reload(project, window, cx)
    }
}

impl Render for FileDiffView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.editor.clone()
    }
}

pub struct FileDiffStyleToolbar {
    file_diff: Option<WeakEntity<FileDiffView>>,
}

impl FileDiffStyleToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { file_diff: None }
    }

    fn file_diff(&self) -> Option<Entity<FileDiffView>> {
        self.file_diff.as_ref()?.upgrade()
    }
}

impl EventEmitter<ToolbarItemEvent> for FileDiffStyleToolbar {}

impl ToolbarItemView for FileDiffStyleToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.file_diff = active_pane_item
            .and_then(|item| item.act_as::<FileDiffView>(cx))
            .map(|entity| entity.downgrade());

        if self.file_diff.is_some() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for FileDiffStyleToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(file_diff) = self.file_diff() else {
            return Empty.into_any_element();
        };

        let editor = file_diff.read(cx).editor.clone();

        h_flex()
            .pl_0p5()
            .gap_1()
            .child(DiffStyleControls::new(editor))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use editor::test::editor_test_context::assert_state_with_diff;
    use gpui::{BorrowAppContext, TestAppContext, VisualTestContext};
    use language::{Language, LanguageConfig};
    use project::{FakeFs, Fs, Project};
    use settings::{DiffViewStyle, SettingsStore};
    use std::path::{Path, PathBuf};
    use unindent::unindent;
    use util::path;
    use workspace::{MultiWorkspace, SaveIntent};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Unified);
                });
            });
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });
    }

    #[gpui::test]
    async fn test_diff_view(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.txt": "old line 1\nline 2\nold line 3\nline 4\n",
                "new_file.txt": "new line 1\nline 2\nnew line 3\nline 4\n"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    path!("/test/old_file.txt").into(),
                    path!("/test/new_file.txt").into(),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        // Verify initial diff
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                - old line 1
                + ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                ",
            ),
        );

        // Modify the new file on disk
        fs.save(
            path!("/test/new_file.txt").as_ref(),
            &unindent(
                "
                new line 1
                line 2
                new line 3
                line 4
                new line 5
                ",
            )
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        // The diff now reflects the changes to the new file
        cx.executor().advance_clock(RECALCULATE_DIFF_DEBOUNCE);
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                - old line 1
                + ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                + new line 5
                ",
            ),
        );

        // Modify the old file on disk
        fs.save(
            path!("/test/old_file.txt").as_ref(),
            &unindent(
                "
                new line 1
                line 2
                old line 3
                line 4
                ",
            )
            .into(),
            Default::default(),
        )
        .await
        .unwrap();

        // The diff now reflects the changes to the new file
        cx.executor().advance_clock(RECALCULATE_DIFF_DEBOUNCE);
        assert_state_with_diff(
            &diff_view.read_with(cx, |diff_view, cx| {
                diff_view.editor.read(cx).rhs_editor().clone()
            }),
            cx,
            &unindent(
                "
                  ˇnew line 1
                  line 2
                - old line 3
                + new line 3
                  line 4
                + new line 5
                ",
            ),
        );

        diff_view.read_with(cx, |diff_view, cx| {
            assert_eq!(
                diff_view.tab_content_text(0, cx),
                "old_file.txt ↔ new_file.txt"
            );
            assert_eq!(
                diff_view.tab_tooltip_text(cx).unwrap(),
                format!(
                    "{} ↔ {}",
                    path!("test/old_file.txt"),
                    path!("test/new_file.txt")
                )
            );
            let (breadcrumbs, _) = diff_view.breadcrumbs(cx).unwrap();
            assert_eq!(
                breadcrumbs
                    .iter()
                    .map(|crumb| crumb.text.as_ref())
                    .collect::<Vec<_>>(),
                vec!["old_file.txt ↔ new_file.txt"]
            );
        });

        let toolbar = cx.new(FileDiffStyleToolbar::new);
        let location = toolbar.update_in(cx, |toolbar, window, cx| {
            toolbar.set_active_pane_item(Some(&diff_view), window, cx)
        });
        assert_eq!(location, ToolbarItemLocation::PrimaryLeft);
        assert_eq!(
            toolbar.read_with(cx, |toolbar, _| toolbar.file_diff()),
            Some(diff_view.clone())
        );

        let location = toolbar.update_in(cx, |toolbar, window, cx| {
            toolbar.set_active_pane_item(None, window, cx)
        });
        assert_eq!(location, ToolbarItemLocation::Hidden);
        assert_eq!(
            toolbar.read_with(cx, |toolbar, _| toolbar.file_diff()),
            None
        );
    }

    #[gpui::test]
    async fn test_split_diff_view_highlights_base_text_after_language_load(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.rs": "fn main() {}\n",
                "new_file.rs": "fn main() { unimplemented!() }\n",
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    path!("/test/old_file.rs").into(),
                    path!("/test/new_file.rs").into(),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        // Language detection completes only after the diff view was created,
        // as happens on startup with `zed -n --diff old new`.
        let language = Arc::new(Language::new(
            LanguageConfig {
                name: "Rust".into(),
                ..LanguageConfig::default()
            },
            None,
        ));
        diff_view.update(cx, |diff_view, cx| {
            diff_view.new_buffer.update(cx, |buffer, cx| {
                buffer.set_language(Some(language.clone()), cx);
            });
        });
        cx.run_until_parked();

        let lhs_language = diff_view.read_with(cx, |diff_view, cx| {
            let lhs_editor = diff_view
                .editor
                .read(cx)
                .lhs_editor()
                .expect("diff view should be split")
                .clone();
            let buffer = lhs_editor
                .read(cx)
                .buffer()
                .read(cx)
                .all_buffers()
                .into_iter()
                .next()
                .expect("lhs multibuffer should have a buffer");
            buffer.read(cx).language().map(|language| language.name())
        });
        assert_eq!(lhs_language, Some("Rust".into()));
    }

    #[gpui::test]
    async fn test_save_changes_in_diff_view(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/test"),
            serde_json::json!({
                "old_file.txt": "old line 1\nline 2\nold line 3\nline 4\n",
                "new_file.txt": "new line 1\nline 2\nnew line 3\nline 4\n"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/test").as_ref()], cx).await;

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let new_buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(path!("/test/new_file.txt"), cx)
            })
            .await
            .expect("open RHS file");
        workspace.update_in(cx, |workspace, window, cx| {
            let editor = cx.new(|cx| Editor::for_buffer(new_buffer, Some(project), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });

        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open(
                    PathBuf::from(path!("/test/old_file.txt")),
                    PathBuf::from(path!("/test/new_file.txt")),
                    None,
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();

        diff_view.update_in(cx, |diff_view, window, cx| {
            diff_view.editor.update(cx, |splittable, cx| {
                splittable.rhs_editor().update(cx, |editor, cx| {
                    editor.insert("modified ", window, cx);
                });
            });
        });

        diff_view.update_in(cx, |diff_view, _, cx| {
            let buffer = diff_view.new_buffer.read(cx);
            assert!(buffer.is_dirty(), "Buffer should be dirty after edits");
        });

        let save_task = workspace.update_in(cx, |workspace, window, cx| {
            assert_eq!(workspace.active_pane().read(cx).items_len(), 2);
            assert_eq!(
                workspace.active_item_as::<FileDiffView>(cx),
                Some(diff_view.clone())
            );
            workspace.save_active_item(SaveIntent::Save, window, cx)
        });
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_new_path());
        save_task.await.expect("Save should succeed");

        let saved_content = fs.load(path!("/test/new_file.txt").as_ref()).await.unwrap();
        assert_eq!(
            saved_content,
            "modified new line 1\nline 2\nnew line 3\nline 4\n"
        );

        assert!(!cx.update(|_, cx| diff_view.is_dirty(cx)));

        let save_as = workspace.update_in(cx, |workspace, window, cx| {
            workspace.save_active_item(SaveIntent::SaveAs, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_new_path_selection(|_| Some(path!("/test/new_file.txt").into()));
        save_as.await.expect("save as the same file");
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.active_pane().read(cx).items_len(), 2);
        });
    }

    #[gpui::test]
    async fn test_close_last_untitled_rhs_view(cx: &mut TestAppContext) {
        init_test(cx);
        let project = Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        let editor = workspace
            .update_in(cx, Editor::new_in_workspace)
            .await
            .expect("RHS tab");
        let diff = cx
            .update(|window, cx| {
                let left = cx.new(|cx| Buffer::local("left", cx));
                let right = editor.singleton_editor_buffer(cx).expect("RHS buffer");
                FileDiffView::open_buffers(left, right, workspace.downgrade(), window, cx)
            })
            .await
            .expect("compare buffers");
        let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());
        let close = |id, cx: &mut VisualTestContext| {
            pane.update_in(cx, |pane, window, cx| {
                pane.close_item_by_id(id, SaveIntent::Close, window, cx)
            })
        };
        close(editor.entity_id(), cx).await.expect("close RHS tab");
        drop(editor);
        let rhs = diff.read_with(cx, |view, cx| view.editor.read(cx).rhs_editor().clone());
        rhs.update_in(cx, |editor, window, cx| {
            editor.insert("unsaved", window, cx)
        });
        assert!(workspace.read_with(cx, |workspace, _| workspace.is_edited()));

        let close_diff = close(diff.entity_id(), cx);
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        close_diff.await.expect("cancel closing the diff");
        pane.read_with(cx, |pane, cx| {
            assert!(pane.index_for_item(&diff).is_some());
            assert!(diff.is_dirty(cx));
        });

        let close_workspace = workspace.update_in(cx, |workspace, window, cx| {
            workspace.prepare_to_close(workspace::CloseIntent::ReplaceWindow, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_prompt_answer("Cancel");
        assert!(!close_workspace.await.expect("cancel closing the workspace"));
    }

    #[gpui::test]
    async fn test_save_untitled_rhs_from_diff(cx: &mut TestAppContext) {
        assert_save_untitled_rhs(SaveIntent::Save, cx).await;
    }

    #[gpui::test]
    async fn test_save_as_untitled_rhs_from_diff(cx: &mut TestAppContext) {
        assert_save_untitled_rhs(SaveIntent::SaveAs, cx).await;
    }

    async fn assert_save_untitled_rhs(intent: SaveIntent, cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let root = Path::new(path!("/test"));
        fs.create_dir(root).await.expect("create project directory");
        let project = Project::test(fs.clone(), [root], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        let add_untitled_tab = async |text: &str, cx: &mut VisualTestContext| {
            let editor = workspace
                .update_in(cx, Editor::new_in_workspace)
                .await
                .expect("new tab");
            editor.update_in(cx, |editor, window, cx| {
                editor.insert(text, window, cx);
                editor.singleton_editor_buffer(cx).expect("untitled buffer")
            })
        };
        let old_buffer = add_untitled_tab("left\n", cx).await;
        let new_buffer = add_untitled_tab("right\n", cx).await;
        let diff_view = workspace
            .update_in(cx, |workspace, window, cx| {
                FileDiffView::open_buffers(
                    old_buffer.clone(),
                    new_buffer.clone(),
                    workspace.weak_handle(),
                    window,
                    cx,
                )
            })
            .await
            .expect("compare untitled buffers");
        let rhs_editor =
            diff_view.read_with(cx, |view, cx| view.editor.read(cx).rhs_editor().clone());
        rhs_editor.update_in(cx, |editor, window, cx| {
            editor.insert("edited ", window, cx)
        });

        let prompt_to_save = |cx: &mut VisualTestContext| {
            let task = workspace.update_in(cx, |workspace, window, cx| {
                assert_eq!(
                    workspace.active_item_as::<FileDiffView>(cx),
                    Some(diff_view.clone())
                );
                assert_eq!(
                    diff_view.suggested_filename(cx),
                    rhs_editor.suggested_filename(cx)
                );
                workspace.save_active_item(intent, window, cx)
            });
            cx.run_until_parked();
            assert!(cx.did_prompt_for_new_path());
            task
        };
        let save = prompt_to_save(cx);
        cx.simulate_new_path_selection(|_| None);
        save.await.expect("cancel save");
        new_buffer.read_with(cx, |buffer, _| {
            assert!(buffer.file().is_none());
            assert!(buffer.is_dirty());
            assert_eq!(buffer.text(), "edited right\n");
        });

        let path = root.join("saved.txt");
        let save = prompt_to_save(cx);
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        save.await.expect("save RHS");
        assert_eq!(
            fs.load(&path)
                .await
                .expect("saved file")
                .replace("\r\n", "\n"),
            "edited right\n"
        );
        new_buffer.read_with(cx, |buffer, cx| {
            assert_eq!(
                buffer
                    .file()
                    .and_then(|file| file.as_local())
                    .map(|file| file.abs_path(cx)),
                Some(path)
            );
            assert_eq!(buffer.text(), "edited right\n");
            assert!(!buffer.is_dirty());
        });
        old_buffer.read_with(cx, |buffer, _| {
            assert!(buffer.file().is_none());
            assert_eq!(buffer.text(), "left\n");
            assert!(buffer.is_dirty());
        });
    }
}
