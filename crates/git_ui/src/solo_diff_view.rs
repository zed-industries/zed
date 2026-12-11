use crate::{
    git_panel::GitStatusEntry, git_panel_settings::GitPanelSettings, git_status_icon,
    staged_diff::StagedDiffHunkRenderer, unstaged_diff::UnstagedDiffHunkRenderer,
};
use anyhow::{Context as _, Result};
use buffer_diff::DiffHunkSecondaryStatus;
use editor::{
    DefaultDiffHunkRenderer, DiffHunkRenderer, DiffStyleControls, Direction, Editor, EditorEvent,
    EditorSettings, SplittableEditor, ToggleSplitDiff,
    actions::{GoToHunk, GoToPreviousHunk},
    file_status_label_color,
};
use git::{
    Commit, Restore, StageAndNext, StageFile, ToggleStaged, UnstageAndNext, UnstageFile,
    repository::RepoPath, status::StageStatus,
};
use gpui::{
    Action, App, AppContext as _, AsyncApp, Context, Empty, Entity, EventEmitter, FocusHandle,
    Focusable, HighlightStyle, IntoElement, Render, Subscription, Task, WeakEntity, Window,
};
use language::{Anchor, Buffer, Capability, HighlightedText, OffsetRangeExt as _, Point};
use multi_buffer::{MultiBuffer, PathKey, excerpt_context_lines};
use project::{
    Project, ProjectPath,
    git_store::{
        GitStoreEvent, Repository, RepositoryEvent, RepositoryId,
        diff_buffer_list::{DiffBase, LoadedDiffBuffer, load_diff_buffer},
    },
};
use settings::{Settings, SettingsStore, StatusStyle};
use std::{
    any::{Any, TypeId},
    ops::Range,
    sync::Arc,
};
use ui::{ContextMenu, DiffStat, Divider, PopoverMenu, Tooltip, prelude::*};
use util::{
    ResultExt as _,
    paths::{PathExt as _, PathStyle},
};
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace,
    item::{ItemEvent, SaveOptions},
    notifications::{NotifyResultExt, NotifyTaskExt},
    searchable::SearchableItemHandle,
};

/// Keeps track of a task that loads the [`LoadedDiffBuffer`] for a given
/// [`DiffBase`].
///
/// Makes it possible to determine whether the task should be cancelled, in case
/// the user picks a different [`DiffBase`] while loading wasn't yet finished.
struct LoadDiffTask {
    diff_base: DiffBase,
    _task: Task<()>,
}

pub struct SoloDiffView {
    repository: Entity<Repository>,
    repository_id: RepositoryId,
    repo_path: RepoPath,
    diff_base: DiffBase,
    loaded_diff_buffer: LoadedDiffBuffer,
    editor: Entity<SplittableEditor>,
    workspace: WeakEntity<Workspace>,
    showing_full_file: bool,
    load_diff_base_task: Option<LoadDiffTask>,
    _settings_subscription: Subscription,
    _git_store_subscription: Option<Subscription>,
}

impl SoloDiffView {
    pub fn open_or_focus(
        entry: GitStatusEntry,
        repository: Entity<Repository>,
        diff_base: DiffBase,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let Some(workspace) = workspace.upgrade() else {
            return Task::ready(Err(anyhow::anyhow!("workspace was dropped")));
        };

        let existing = Self::find_existing(
            workspace.read(cx),
            &repository,
            &entry.repo_path,
            &diff_base,
            cx,
        );

        if let Some(existing) = existing {
            workspace.update(cx, |workspace, cx| {
                workspace.activate_item(&existing, true, true, window, cx);
            });
            return Task::ready(Ok(existing));
        }

        let Some(project_path) = repository
            .read(cx)
            .repo_path_to_project_path(&entry.repo_path, cx)
        else {
            return Task::ready(Err(anyhow::anyhow!(
                "could not resolve repository path {:?}",
                entry.repo_path
            )));
        };

        let project = workspace.read(cx).project().clone();
        let git_store = project.read(cx).git_store().clone();
        let repo_path = entry.repo_path;
        window.spawn(cx, async move |cx| {
            let loaded_diff_buffer = load_diff_buffer(
                diff_base.clone(),
                None,
                repo_path.clone(),
                project_path,
                repository.clone(),
                git_store,
                false,
                cx,
            )
            .await?;

            workspace.update_in(cx, |workspace, window, cx| {
                let workspace_handle = cx.entity();
                let view = cx.new(|cx| {
                    Self::new(
                        project,
                        repository,
                        repo_path,
                        diff_base,
                        loaded_diff_buffer,
                        workspace_handle,
                        window,
                        cx,
                    )
                });

                workspace.add_item_to_active_pane(Box::new(view.clone()), None, true, window, cx);

                view
            })
        })
    }

    async fn buffer_diff_for_diff_base(
        project: &Entity<Project>,
        worktree_buffer: Entity<Buffer>,
        diff_base: &DiffBase,
        cx: &mut AsyncApp,
    ) -> Result<LoadedDiffBuffer> {
        let (display_buffer, diff) = match diff_base {
            DiffBase::Head | DiffBase::Merge { .. } => {
                let diff = project
                    .update(cx, |project, cx| {
                        project.open_uncommitted_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (worktree_buffer.clone(), diff)
            }
            DiffBase::Index => {
                let diff = project
                    .update(cx, |project, cx| {
                        project.open_unstaged_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (worktree_buffer.clone(), diff)
            }
            DiffBase::Staged => {
                let (diff, index_buffer) = project
                    .update(cx, |project, cx| {
                        project.open_staged_diff(worktree_buffer.clone(), cx)
                    })
                    .await?;
                (index_buffer, diff)
            }
        };
        Ok(LoadedDiffBuffer {
            display_buffer,
            main_buffer: worktree_buffer,
            diff,
            conflict_set: None,
            is_submodule: false,
        })
    }

    fn diff_hunk_renderer_for_diff_base(diff_base: &DiffBase) -> Arc<dyn DiffHunkRenderer> {
        match diff_base {
            DiffBase::Head | DiffBase::Merge { .. } => Arc::new(DefaultDiffHunkRenderer),
            DiffBase::Index => Arc::new(UnstagedDiffHunkRenderer),
            DiffBase::Staged => Arc::new(StagedDiffHunkRenderer),
        }
    }

    fn new(
        project: Entity<Project>,
        repository: Entity<Repository>,
        repo_path: RepoPath,
        diff_base: DiffBase,
        loaded_diff_buffer: LoadedDiffBuffer,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let repository_id = repository.read(cx).id;
        let showing_full_file = EditorSettings::get_global(cx).file_diff.show_full_file;
        let multibuffer = cx.new(|cx| {
            Self::build_multibuffer(
                loaded_diff_buffer.main_buffer.clone(),
                loaded_diff_buffer.display_buffer.clone(),
                loaded_diff_buffer.diff.clone(),
                showing_full_file,
                cx,
            )
        });
        let is_read_only = diff_base == DiffBase::Staged
            || loaded_diff_buffer.display_buffer.read(cx).capability() != Capability::ReadWrite;
        let renderer = Self::diff_hunk_renderer_for_diff_base(&diff_base);
        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer,
                project.clone(),
                workspace.clone(),
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(renderer), cx);
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_read_only(is_read_only);
                editor.set_should_serialize(false, cx);
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
                let snapshot = editor.snapshot(window, cx);
                editor.go_to_hunk_before_or_after_position(
                    &snapshot,
                    language::Point::new(0, 0),
                    Direction::Next,
                    true,
                    window,
                    cx,
                );
            });
            editor
        });

        let mut previous_diff_view_style = EditorSettings::get_global(cx).diff_view_style;
        let settings_subscription =
            cx.observe_global_in::<SettingsStore>(window, move |this, window, cx| {
                let diff_view_style = EditorSettings::get_global(cx).diff_view_style;
                if diff_view_style != previous_diff_view_style {
                    this.editor.update(cx, |editor, cx| {
                        if editor.diff_view_style() != diff_view_style {
                            editor.toggle_split(&ToggleSplitDiff, window, cx);
                        }
                    });
                    previous_diff_view_style = diff_view_style;
                    cx.notify();
                }
            });

        let git_store_subscription = loaded_diff_buffer.is_submodule.then(|| {
            let git_store = project.read(cx).git_store().clone();
            cx.subscribe_in(&git_store, window, |this, _, event, window, cx| {
                if let GitStoreEvent::RepositoryUpdated(
                    event_repo_id,
                    RepositoryEvent::StatusesChanged | RepositoryEvent::HeadChanged,
                    _,
                ) = event
                    && *event_repo_id == this.repository_id
                {
                    let target_diff_base = this
                        .load_diff_base_task
                        .as_ref()
                        .map(|pending| pending.diff_base.clone())
                        .unwrap_or_else(|| this.diff_base.clone());
                    this.load_diff_base(target_diff_base, window, cx);
                }
            })
        });

        Self {
            repository,
            repository_id,
            repo_path,
            diff_base,
            loaded_diff_buffer,
            editor,
            workspace: workspace.downgrade(),
            showing_full_file,
            load_diff_base_task: None,
            _settings_subscription: settings_subscription,
            _git_store_subscription: git_store_subscription,
        }
    }

    fn build_multibuffer(
        worktree_buffer: Entity<Buffer>,
        display_buffer: Entity<Buffer>,
        diff: Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        cx: &mut Context<MultiBuffer>,
    ) -> MultiBuffer {
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, showing_full_file, cx);

        // The capability comes from the worktree buffer rather than the display
        // buffer, so that a view opened on the read-only index buffer can become
        // editable when switched to another diff base.
        // If the worktree buffer's capability changes while the staged diff is
        // shown, the multibuffer does not pick that up, since that buffer is
        // not one of its excerpts at the time. Known limitation but feels
        // unlikely to be hit.
        let mut multibuffer = MultiBuffer::without_headers(worktree_buffer.read(cx).capability());
        multibuffer.set_excerpts_for_buffer(display_buffer, ranges, context_line_count, cx);
        multibuffer.add_diff(diff, cx);
        multibuffer
    }

    fn excerpt_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        cx: &App,
    ) -> (Vec<Range<Point>>, u32) {
        if showing_full_file {
            (vec![Point::zero()..buffer.read(cx).max_point()], 0)
        } else {
            (
                Self::hunk_ranges(buffer, diff, cx),
                excerpt_context_lines(cx),
            )
        }
    }

    fn hunk_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        cx: &App,
    ) -> Vec<Range<Point>> {
        let buffer = buffer.read(cx);
        diff.read(cx)
            .snapshot(cx)
            .hunks_intersecting_range(
                Anchor::min_for_buffer(buffer.remote_id())
                    ..Anchor::max_for_buffer(buffer.remote_id()),
                buffer,
            )
            .map(|diff_hunk| diff_hunk.buffer_range.to_point(buffer))
            .collect()
    }

    fn set_showing_full_file(&mut self, showing_full_file: bool, cx: &mut Context<Self>) {
        if self.showing_full_file == showing_full_file {
            return;
        }

        let display_buffer = self.loaded_diff_buffer.display_buffer.clone();
        let diff = self.loaded_diff_buffer.diff.clone();
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, showing_full_file, cx);

        self.editor.update(cx, |editor, cx| {
            let path = PathKey::for_buffer(&display_buffer, cx);
            editor.remove_excerpts_for_path(path.clone(), cx);
            editor.update_excerpts_for_path(
                path,
                display_buffer,
                ranges,
                context_line_count,
                diff,
                cx,
            );
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
            });
        });

        self.showing_full_file = showing_full_file;
        cx.notify();
    }

    fn matches(
        &self,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        diff_base: &DiffBase,
        cx: &App,
    ) -> bool {
        self.repository_id == repository.read(cx).id
            && &self.repo_path == repo_path
            && &self.diff_base == diff_base
    }

    pub fn diff_base_for_repo_path(
        &self,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        cx: &App,
    ) -> Option<DiffBase> {
        if self.repository_id == repository.read(cx).id && &self.repo_path == repo_path {
            Some(self.diff_base.clone())
        } else {
            None
        }
    }

    /// Returns the project path of the buffer's file, if it has one. Unlike
    /// `Buffer::file` + `File::as_local`, this also works for remote files.
    fn buffer_project_path(buffer: &Entity<Buffer>, cx: &App) -> Option<ProjectPath> {
        buffer.read(cx).file().map(|file| ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: file.path().clone(),
        })
    }

    fn button_states(&self, cx: &App) -> SoloDiffButtonStates {
        let editor = self.editor.read(cx).rhs_editor().read(cx);
        let multibuffer = editor.buffer().read(cx);
        let snapshot = multibuffer.snapshot(cx);
        let prev_next = snapshot.diff_hunks().next().is_some();
        let mut selection = true;

        let mut ranges = editor
            .selections
            .disjoint_anchor_ranges()
            .collect::<Vec<_>>();
        if !ranges.iter().any(|range| range.start != range.end) {
            selection = false;
            let anchor = editor.selections.newest_anchor().head();
            if let Some((_, excerpt_range)) = snapshot.excerpt_containing(anchor..anchor)
                && let Some(range) = snapshot
                    .anchor_in_buffer(excerpt_range.context.start)
                    .zip(snapshot.anchor_in_buffer(excerpt_range.context.end))
                    .map(|(start, end)| start..end)
            {
                ranges = vec![range];
            } else {
                ranges = Vec::new();
            }
        }

        let mut stage = false;
        let mut unstage = false;
        for hunk in editor.diff_hunks_in_ranges(&ranges, &snapshot) {
            match self.diff_base {
                DiffBase::Index => {
                    stage = true;
                }
                DiffBase::Staged => {
                    unstage = true;
                }
                DiffBase::Head | DiffBase::Merge { .. } => match hunk.status.secondary {
                    DiffHunkSecondaryStatus::HasSecondaryHunk
                    | DiffHunkSecondaryStatus::SecondaryHunkAdditionPending => {
                        stage = true;
                    }
                    DiffHunkSecondaryStatus::OverlapsWithSecondaryHunk => {
                        stage = true;
                        unstage = true;
                    }
                    DiffHunkSecondaryStatus::NoSecondaryHunk
                    | DiffHunkSecondaryStatus::SecondaryHunkRemovalPending => {
                        unstage = true;
                    }
                },
            }
        }

        let diff_operations = self.loaded_diff_buffer.diff.read(cx).operations();
        let supports_staging = diff_operations
            .as_ref()
            .is_some_and(|operations| operations.supports_staging());
        let supports_unstaging = diff_operations
            .as_ref()
            .is_some_and(|operations| operations.supports_unstaging());
        let supports_restore = diff_operations
            .as_ref()
            .is_some_and(|operations| operations.supports_restore());
        stage &= supports_staging;
        unstage &= supports_unstaging;

        let stage_status = self
            .repository
            .read(cx)
            .status_for_path(&self.repo_path)
            .map(|entry| entry.status.staging())
            .unwrap_or(StageStatus::Unstaged);
        let (show_stage_file, file_action_enabled) = match self.diff_base {
            DiffBase::Index => (true, stage_status.has_unstaged()),
            DiffBase::Staged => (false, stage_status.has_staged()),
            DiffBase::Head | DiffBase::Merge { .. } => {
                let has_unstaged = stage_status.has_unstaged();

                (has_unstaged, has_unstaged || stage_status.has_staged())
            }
        };

        SoloDiffButtonStates {
            stage,
            unstage,
            restore: (stage || unstage) && supports_restore,
            prev_next,
            selection,
            show_stage_file,
            file_action_enabled,
        }
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        self.focus_handle(cx).focus(window, cx);
        let action = action.boxed_clone();
        cx.defer(move |cx| {
            cx.dispatch_action(action.as_ref());
        });
    }

    fn change_file_stage(&self, stage: bool, window: &mut Window, cx: &mut Context<Self>) {
        let repository = self.repository.clone();
        let repo_path = self.repo_path.clone();
        let workspace = self.workspace.clone();
        let task = cx.spawn(async move |_, cx| {
            repository
                .update(cx, |repository, cx| {
                    if stage {
                        repository.stage_entries(vec![repo_path], cx)
                    } else {
                        repository.unstage_entries(vec![repo_path], cx)
                    }
                })
                .await
                .with_context(|| {
                    if stage {
                        "failed to stage file"
                    } else {
                        "failed to unstage file"
                    }
                })
        });
        task.detach_and_notify_err(workspace, window, cx);
    }

    /// Attempts to find an existing [`SoloDiffView`] for the given repository
    /// path and diff base.
    fn find_existing(
        workspace: &Workspace,
        repository: &Entity<Repository>,
        repo_path: &RepoPath,
        diff_base: &DiffBase,
        cx: &App,
    ) -> Option<Entity<Self>> {
        workspace
            .items_of_type::<Self>(cx)
            .find(|view| view.read(cx).matches(repository, repo_path, diff_base, cx))
    }

    fn submodule_diff_unchanged(
        current: &LoadedDiffBuffer,
        next: &LoadedDiffBuffer,
        cx: &App,
    ) -> bool {
        let base_text = |diff: &Entity<buffer_diff::BufferDiff>| diff.read(cx).base_text_string(cx);
        let secondary_base_text = |diff: &Entity<buffer_diff::BufferDiff>| {
            diff.read(cx)
                .secondary_diff()
                .and_then(|secondary| secondary.read(cx).base_text_string(cx))
        };
        current.display_buffer.read(cx).text() == next.display_buffer.read(cx).text()
            && base_text(&current.diff) == base_text(&next.diff)
            && secondary_base_text(&current.diff) == secondary_base_text(&next.diff)
    }

    /// Applies the given [`LoadedDiffBuffer`] to this view as its new
    /// [`DiffBase`], replacing its excerpts, hunk renderer and read-only state
    /// in place.
    fn set_diff_base(
        &mut self,
        diff_base: DiffBase,
        loaded_diff_buffer: LoadedDiffBuffer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.diff_base == diff_base
            && self.loaded_diff_buffer.is_submodule
            && loaded_diff_buffer.is_submodule
            && Self::submodule_diff_unchanged(&self.loaded_diff_buffer, &loaded_diff_buffer, cx)
        {
            return;
        }

        let previous_path = PathKey::for_buffer(&self.loaded_diff_buffer.display_buffer, cx);
        let display_buffer = loaded_diff_buffer.display_buffer.clone();
        let diff = loaded_diff_buffer.diff.clone();
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, self.showing_full_file, cx);
        let renderer = Self::diff_hunk_renderer_for_diff_base(&diff_base);
        let is_read_only = diff_base == DiffBase::Staged
            || loaded_diff_buffer.display_buffer.read(cx).capability() != Capability::ReadWrite;

        self.editor.update(cx, |editor, cx| {
            editor.remove_excerpts_for_path(previous_path, cx);
            editor.update_excerpts_for_path(
                PathKey::for_buffer(&display_buffer, cx),
                display_buffer,
                ranges,
                context_line_count,
                diff,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(renderer), cx);
            editor.rhs_editor().update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);

                editor.set_read_only(is_read_only);
                editor.go_to_hunk_before_or_after_position(
                    &snapshot,
                    Point::new(0, 0),
                    Direction::Next,
                    true,
                    window,
                    cx,
                );
            })
        });

        self.diff_base = diff_base;
        self.loaded_diff_buffer = loaded_diff_buffer;

        cx.notify();
    }

    /// Loads the diff for the given [`DiffBase`] and, once ready, applies it to
    /// this view.
    fn load_diff_base(&mut self, diff_base: DiffBase, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let project = workspace.read(cx).project().clone();
        let buffer = self.loaded_diff_buffer.main_buffer.clone();
        let is_submodule = self.loaded_diff_buffer.is_submodule;
        let repository = self.repository.clone();
        let repo_path = self.repo_path.clone();
        let workspace = self.workspace.clone();
        let diff_base_clone = diff_base.clone();
        let task = cx.spawn_in(window, async move |solo_diff_view, cx| {
            let loaded_diff_buffer = if is_submodule {
                let project_path = repository.read_with(cx, |repo, cx| {
                    repo.repo_path_to_project_path(&repo_path, cx)
                });
                let git_store = project.read_with(cx, |project, _| project.git_store().clone());
                match project_path {
                    Some(project_path) => load_diff_buffer(
                        diff_base_clone.clone(),
                        None,
                        repo_path,
                        project_path,
                        repository,
                        git_store,
                        false,
                        cx,
                    )
                    .await
                    .notify_workspace_async_err(workspace, cx),
                    None => None,
                }
            } else {
                Self::buffer_diff_for_diff_base(&project, buffer, &diff_base_clone, cx)
                    .await
                    .notify_workspace_async_err(workspace, cx)
            };

            solo_diff_view
                .update_in(cx, |solo_diff_view, window, cx| {
                    // Clear the pending load on both success and failure so the
                    // same base can be retried.
                    solo_diff_view.load_diff_base_task.take();

                    if let Some(loaded_diff_buffer) = loaded_diff_buffer {
                        solo_diff_view.set_diff_base(
                            diff_base_clone,
                            loaded_diff_buffer,
                            window,
                            cx,
                        );
                    }
                })
                .log_err();
        });

        self.load_diff_base_task = Some(LoadDiffTask {
            diff_base,
            _task: task,
        })
    }

    /// Switches the [`DiffBase`] of the given [`SoloDiffView`] entity to the
    /// one provided unless there's an existing [`SoloDiffView`] for that same
    /// [`RepoPath`] and [`DiffBase`], in that case, that view will be focused
    /// instead.
    ///
    /// Does nothing if the view already has the provided [`DiffBase`].
    fn switch_diff_base(
        solo_diff_view: &Entity<Self>,
        diff_base: DiffBase,
        window: &mut Window,
        cx: &mut App,
    ) {
        // If the provided `DiffBase` is already the one being loaded, do
        // nothing, to avoid dropping the existing task and doing duplicate
        // work.
        //
        // Otherwise, ensure that the task is dropped before switching to a new
        // base, as an older task might still be in flight and, not doing so,
        // would lead to the diff base being updated to the previous task's
        // diff.
        if let Some(pending) = &solo_diff_view.read(cx).load_diff_base_task {
            if pending.diff_base == diff_base {
                return;
            }

            solo_diff_view.update(cx, |view, _| view.load_diff_base_task.take());
        }

        let view = solo_diff_view.read(cx);
        if view.diff_base == diff_base {
            return;
        }

        let repository = view.repository.clone();
        let repo_path = view.repo_path.clone();
        let workspace = view.workspace.clone();
        let Some(workspace) = workspace.upgrade() else {
            return;
        };

        match Self::find_existing(workspace.read(cx), &repository, &repo_path, &diff_base, cx) {
            Some(existing) => {
                workspace.update(cx, |workspace, cx| {
                    workspace.activate_item(&existing, true, true, window, cx)
                });
            }
            None => {
                solo_diff_view.update(cx, |view, cx| view.load_diff_base(diff_base, window, cx))
            }
        }
    }
}

impl EventEmitter<EditorEvent> for SoloDiffView {}

impl Focusable for SoloDiffView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for SoloDiffView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Diff).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        let file_name = self
            .loaded_diff_buffer
            .main_buffer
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
            .unwrap_or_else(|| {
                self.repo_path
                    .as_ref()
                    .display(PathStyle::local())
                    .into_owned()
            });
        match self.diff_base {
            DiffBase::Index | DiffBase::Staged => {
                format!("{file_name} ({})", diff_base_label(&self.diff_base)).into()
            }
            DiffBase::Head | DiffBase::Merge { .. } => file_name.into(),
        }
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(
            self.loaded_diff_buffer
                .main_buffer
                .read(cx)
                .file()
                .map(|file| file.full_path(cx).compact().to_string_lossy().into_owned())
                .unwrap_or_else(|| {
                    self.repo_path
                        .as_ref()
                        .display(PathStyle::local())
                        .into_owned()
                })
                .into(),
        )
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Solo Diff View Opened")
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
        } else if type_id == TypeId::of::<SplittableEditor>() {
            None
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
        // The index buffer's historic file is excluded from editor project paths,
        // so staged views need the worktree buffer's path instead.
        self.editor
            .read(cx)
            .active_project_path(cx)
            .or_else(|| Self::buffer_project_path(&self.loaded_diff_buffer.main_buffer, cx))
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

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<gpui::Font>)> {
        let text: SharedString = self
            .repo_path
            .as_ref()
            .display(PathStyle::local())
            .into_owned()
            .into();

        // When the git panel is set to convey status via label color rather
        // than an icon, tint the whole path like multibuffer headers do.
        let mut highlights = Vec::new();
        if GitPanelSettings::get_global(cx).status_style == StatusStyle::LabelColor
            && let Some(status) = self
                .repository
                .read(cx)
                .status_for_path(&self.repo_path)
                .map(|entry| entry.status)
        {
            highlights.push((
                0..text.len(),
                HighlightStyle::color(file_status_label_color(Some(status)).color(cx)),
            ));
        }

        Some((
            vec![HighlightedText { text, highlights }],
            Some(
                theme_settings::ThemeSettings::get_global(cx)
                    .buffer_font
                    .clone(),
            ),
        ))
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

    fn can_save(&self, cx: &App) -> bool {
        self.editor.read(cx).rhs_editor().read(cx).can_save(cx)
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
}

impl Render for SoloDiffView {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        self.editor.clone()
    }
}

pub struct SoloDiffStyleToolbar {
    solo_diff: Option<WeakEntity<SoloDiffView>>,
}

pub struct SoloDiffGitToolbar {
    solo_diff: Option<WeakEntity<SoloDiffView>>,
}

impl SoloDiffStyleToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { solo_diff: None }
    }

    fn solo_diff(&self) -> Option<Entity<SoloDiffView>> {
        self.solo_diff.as_ref()?.upgrade()
    }

    fn toggle_showing_full_file(&mut self, cx: &mut Context<Self>) {
        if let Some(solo_diff) = self.solo_diff() {
            solo_diff.update(cx, |solo_diff, cx| {
                solo_diff.set_showing_full_file(!solo_diff.showing_full_file, cx);
            });
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for SoloDiffStyleToolbar {}

impl ToolbarItemView for SoloDiffStyleToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.solo_diff = active_pane_item
            .and_then(|item| item.act_as::<SoloDiffView>(cx))
            .map(|entity| entity.downgrade());
        if self.solo_diff.is_some() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

impl Render for SoloDiffStyleToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(solo_diff) = self.solo_diff() else {
            return Empty.into_any_element();
        };

        let (editor_entity, showing_full_file, status) = {
            let solo_diff = solo_diff.read(cx);
            (
                solo_diff.editor.clone(),
                solo_diff.showing_full_file,
                solo_diff
                    .repository
                    .read(cx)
                    .status_for_path(&solo_diff.repo_path)
                    .map(|entry| entry.status),
            )
        };

        let show_status_icon =
            GitPanelSettings::get_global(cx).status_style != StatusStyle::LabelColor;

        let (expand_icon, expand_tooltip) = if showing_full_file {
            (IconName::ChevronDownUp, "Show Changes Only")
        } else {
            (IconName::ChevronUpDown, "Show Full File")
        };

        h_flex()
            .pl_0p5()
            .gap_1()
            .child(
                IconButton::new("solo-diff-toggle-excerpts", expand_icon)
                    .icon_size(IconSize::Small)
                    .tooltip(Tooltip::text(expand_tooltip))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_showing_full_file(cx);
                    })),
            )
            .child(DiffStyleControls::new(editor_entity))
            .child(Divider::vertical().mr_1())
            .when_some(
                show_status_icon.then_some(status).flatten(),
                |this, status| this.child(git_status_icon(status)),
            )
            .into_any_element()
    }
}

impl SoloDiffGitToolbar {
    pub fn new(_: &mut Context<Self>) -> Self {
        Self { solo_diff: None }
    }

    fn solo_diff(&self) -> Option<Entity<SoloDiffView>> {
        self.solo_diff.as_ref()?.upgrade()
    }

    fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(solo_diff) = self.solo_diff() {
            solo_diff.update(cx, |solo_diff, cx| {
                solo_diff.dispatch_action(action, window, cx);
            });
        }
    }

    fn stage_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(solo_diff) = self.solo_diff() {
            solo_diff.update(cx, |solo_diff, cx| {
                solo_diff.change_file_stage(true, window, cx);
            });
        }
    }

    fn unstage_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(solo_diff) = self.solo_diff() {
            solo_diff.update(cx, |solo_diff, cx| {
                solo_diff.change_file_stage(false, window, cx);
            });
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for SoloDiffGitToolbar {}

impl ToolbarItemView for SoloDiffGitToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.solo_diff = active_pane_item
            .and_then(|item| item.act_as::<SoloDiffView>(cx))
            .map(|entity| entity.downgrade());
        if self.solo_diff.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

struct SoloDiffButtonStates {
    stage: bool,
    unstage: bool,
    restore: bool,
    prev_next: bool,
    selection: bool,
    /// Which button to show, "Stage All" when `true` or "Unstage All" when
    /// `false`.
    show_stage_file: bool,
    /// Whether the "Stage All" or "Unstage All" button is enabled.
    file_action_enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use multi_buffer::MultiBufferRow;

    #[gpui::test]
    fn test_changes_only_multibuffer_has_one_buffer_and_expand_controls(cx: &mut TestAppContext) {
        let base_text = (0..20)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let current_text = base_text.replace("line 10", "changed line 10");
        let buffer = cx.new(|cx| Buffer::local(current_text, cx));
        let diff = cx.new(|cx| {
            buffer_diff::BufferDiff::new_with_base_text(
                &base_text,
                &buffer.read(cx).text_snapshot(),
                cx,
            )
        });
        let multibuffer =
            cx.new(|cx| SoloDiffView::build_multibuffer(buffer.clone(), buffer, diff, false, cx));

        let (is_singleton, buffer_count, has_expand_controls) =
            multibuffer.update(cx, |multibuffer, cx| {
                (
                    multibuffer.is_singleton(),
                    multibuffer.snapshot(cx).all_buffer_ids().count(),
                    multibuffer
                        .snapshot(cx)
                        .row_infos(MultiBufferRow(0))
                        .any(|row| row.expand_info.is_some()),
                )
            });

        assert!(!is_singleton);
        assert_eq!(buffer_count, 1);
        assert!(has_expand_controls);
    }

    fn init_test(cx: &mut TestAppContext) {
        zlog::init_test();
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    #[gpui::test]
    async fn test_solo_diff_view_diff_bases(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "partial.rs": "worktree one\nworktree two\nworktree three\n",
            }),
        )
        .await;

        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[(
                "partial.rs",
                TrackedStatus {
                    index_status: StatusCode::Modified,
                    worktree_status: StatusCode::Modified,
                }
                .into(),
            )],
        );
        fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
            state.head_contents.insert(
                repo_path("partial.rs"),
                "head one\nhead two\nhead three\nhead four\n".into(),
            );
            state
                .index_contents
                .insert(repo_path("partial.rs"), "index one\nindex two\n".into());
        })
        .expect("fake repository should exist");

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.read(|cx| {
            project
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .as_local()
                .unwrap()
                .scan_complete()
        })
        .await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("partial.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Modified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::PartiallyStaged,
            diff_stat: None,
        };

        let workspace_handle = workspace.downgrade();
        let unstaged_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry.clone(),
                    repository.clone(),
                    DiffBase::Index,
                    workspace_handle.clone(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        unstaged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Index);
            assert_eq!(view.tab_content_text(0, cx), "partial.rs (Unstaged)");
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "worktree one\nworktree two\nworktree three\n"
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some("index one\nindex two\n")
            );
            assert!(!view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let button_states = view.button_states(cx);
            assert!(button_states.show_stage_file);
            assert!(button_states.file_action_enabled);
        });

        // Ensure that switching diff bases one right after the other ends up
        // with the latest diff base, even if the task for the first one had not
        // yet finished.
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Head, window, cx);
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        unstaged_view.read_with(cx, |view, _| assert_eq!(view.diff_base, DiffBase::Index));

        // Switching to Staged and back should reuse the existing view.
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Staged, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );

            let view = unstaged_view.read(cx);
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            let buffers = editor.buffer().read(cx).all_buffers();

            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 1);
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert_eq!(editor.read_only(cx), true);
            assert_eq!(buffers.len(), 1);
            assert!(buffers.contains(&view.loaded_diff_buffer.display_buffer));
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "index one\nindex two\n"
            );
        });

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );

            let view = unstaged_view.read(cx);
            let editor = view.editor.read(cx).rhs_editor().read(cx);
            let buffers = editor.buffer().read(cx).all_buffers();

            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 1);
            assert_eq!(view.diff_base, DiffBase::Index);
            assert_eq!(editor.read_only(cx), false);
            assert_eq!(buffers.len(), 1);
            assert!(buffers.contains(&view.loaded_diff_buffer.display_buffer));
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "worktree one\nworktree two\nworktree three\n"
            );
        });

        let staged_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Staged,
                    workspace_handle,
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        staged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert_eq!(view.tab_content_text(0, cx), "partial.rs (Staged)");
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                "index one\nindex two\n"
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some("head one\nhead two\nhead three\nhead four\n")
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let button_states = view.button_states(cx);
            assert!(!button_states.restore);
            assert!(!button_states.show_stage_file);
            assert!(button_states.file_action_enabled);
        });

        let project_path = project.read_with(cx, |project, cx| {
            project
                .find_project_path(path!("/project/partial.rs"), cx)
                .expect("partial.rs should have a project path")
        });
        staged_view.read_with(cx, |view, cx| {
            assert!(view.editor.read(cx).active_project_path(cx).is_none());
            assert_eq!(view.active_project_path(cx), Some(project_path.clone()));
        });

        let buffer =
            staged_view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        buffer.update(cx, |buffer, cx| {
            let mut file = project::File::from_dyn(buffer.file())
                .expect("worktree buffer should have a project file")
                .clone();
            file.is_local = false;
            buffer.file_updated(Arc::new(file), cx);
        });

        staged_view.read_with(cx, |view, cx| {
            assert!(
                view.loaded_diff_buffer
                    .main_buffer
                    .read(cx)
                    .file()
                    .expect("file should exist")
                    .as_local()
                    .is_none()
            );
            assert_eq!(view.active_project_path(cx), Some(project_path));
        });
        workspace.read_with(cx, |workspace, cx| {
            assert!(crate::file_diff_entry(workspace, cx).is_some());
        });

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Head, window, cx);
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        staged_view.read_with(cx, |view, _| assert_eq!(view.diff_base, DiffBase::Staged));
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(
                workspace.active_item_as::<SoloDiffView>(cx),
                Some(unstaged_view.clone())
            );
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
        });

        workspace.update_in(cx, |workspace, _, cx| {
            workspace.active_pane().update(cx, |pane, cx| {
                assert_eq!(pane.index_for_item(&unstaged_view), Some(0));
                pane.set_pinned_count(1);
                cx.notify();
            });
        });
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&unstaged_view, DiffBase::Head, window, cx);
        });
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let view = workspace
                .active_item_as::<SoloDiffView>(cx)
                .expect("a solo diff should be active");
            assert_eq!(view.read(cx).diff_base, DiffBase::Head);
            assert_eq!(view.read(cx).tab_content_text(0, cx), "partial.rs");
            assert!(
                view.read(cx)
                    .editor
                    .read(cx)
                    .rhs_editor()
                    .read(cx)
                    .buffer()
                    .read(cx)
                    .all_diff_hunks_expanded()
            );
            assert_eq!(workspace.items_of_type::<SoloDiffView>(cx).count(), 2);
            let pane = workspace.active_pane().read(cx);
            assert_eq!(pane.index_for_item(&view), Some(0));
            assert_eq!(pane.pinned_count(), 1);
        });
    }

    #[gpui::test]
    async fn test_solo_diff_view_and_project_diff_with_submodule(cx: &mut TestAppContext) {
        use crate::project_diff::ProjectDiff;
        use git::repository::{SubmoduleDiffContent, repo_path};
        use git::status::{StatusCode, TrackedStatus};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "extensions": {
                    "colored-zed-icons-theme": {
                        "extension.toml": "id = \"colored-zed-icons-theme\"\n"
                    }
                }
            }),
        )
        .await;

        let submodule_path = "extensions/colored-zed-icons-theme";
        let submodule_status: git::status::FileStatus = TrackedStatus {
            index_status: StatusCode::Modified,
            worktree_status: StatusCode::Modified,
        }
        .into();
        fs.set_status_for_repo(
            Path::new(path!("/project/.git")),
            &[(submodule_path, submodule_status)],
        );
        let head_sha = "65c8206a093cc9fddd5d19940b33b4d3cc8cf641";
        let index_sha = "ce93afe29d2291f4790202af48d7bf9bf3c71ed6";
        let worktree_sha = "9999999999999999999999999999999999999999";
        let head_commit = format!("Subproject commit {head_sha}\n");
        let index_commit = format!("Subproject commit {index_sha}\n");
        let worktree_commit = format!("Subproject commit {worktree_sha}\n");
        fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
            state.submodule_diffs.insert(
                repo_path(submodule_path),
                SubmoduleDiffContent {
                    head: Some(head_commit),
                    index: Some(index_commit),
                    worktree: Some(worktree_commit),
                },
            );
        })
        .expect("fake repository should exist");

        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());

        cx.read(|cx| {
            project
                .read(cx)
                .worktrees(cx)
                .next()
                .unwrap()
                .read(cx)
                .as_local()
                .unwrap()
                .scan_complete()
        })
        .await;
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path(submodule_path),
            status: submodule_status,
            staging: submodule_status.staging(),
            diff_stat: None,
        };
        let workspace_handle = workspace.downgrade();

        let expected_head = format!("Subproject commit {head_sha}\n");
        let expected_index = format!("Subproject commit {index_sha}\n");
        let expected_worktree = format!("Subproject commit {worktree_sha}\n");

        // Opening a SoloDiffView on a submodule directory succeeds and renders Subproject commits.
        let staged_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry.clone(),
                    repository.clone(),
                    DiffBase::Staged,
                    workspace_handle.clone(),
                    window,
                    cx,
                )
            })
            .await
            .expect("opening solo diff for submodule should succeed");
        cx.run_until_parked();

        staged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Staged);
            assert!(view.loaded_diff_buffer.is_submodule);
            assert_eq!(
                view.tab_content_text(0, cx),
                "colored-zed-icons-theme (Staged)"
            );
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                expected_index
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some(expected_head.as_str())
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
            let button_states = view.button_states(cx);
            assert!(!button_states.stage);
            assert!(!button_states.unstage);
            assert!(!button_states.restore);
            assert!(button_states.file_action_enabled);
        });

        // Switching diff base to Uncommitted (HEAD) and Unstaged (Index) works on submodules.
        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Head, window, cx);
        });
        cx.run_until_parked();
        staged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Head);
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                expected_worktree
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some(expected_head.as_str())
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&staged_view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        staged_view.read_with(cx, |view, cx| {
            assert_eq!(view.diff_base, DiffBase::Index);
            assert_eq!(
                view.loaded_diff_buffer.display_buffer.read(cx).text(),
                expected_worktree
            );
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some(expected_index.as_str())
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });

        // ProjectDiff also includes the submodule rather than silently dropping it.
        workspace.update_in(cx, |workspace, window, cx| {
            ProjectDiff::deploy_at(workspace, Some(entry), window, cx);
        });
        cx.run_until_parked();
        let project_diff = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<ProjectDiff>(cx)
                .expect("ProjectDiff should be active")
        });
        project_diff.read_with(cx, |project_diff, cx| {
            let multibuffer = project_diff.multibuffer(cx).read(cx);
            let buffers = multibuffer.all_buffers();
            assert_eq!(buffers.len(), 1);
            let buffer = buffers.iter().next().unwrap();
            assert_eq!(buffer.read(cx).text(), expected_worktree);
            assert_eq!(buffer.read(cx).capability(), Capability::ReadOnly);
        });

        // Deleted regular files do not trigger `load_submodule_diff`, while deleted submodules
        // (absent on disk) are still detected and opened as read-only submodule diffs.
        let deleted_submodule_path = "extensions/deleted-theme";
        let deleted_submodule_sha = "a06bbc9337e04d4d24da8dc2cc22dd4473102c0f";
        let deleted_regular_path = "deleted-regular.rs";
        fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
            state.load_submodule_diff_calls.clear();
            state
                .head_contents
                .insert(repo_path(deleted_regular_path), b"fn main() {}\n".to_vec());
            state
                .index_contents
                .insert(repo_path(deleted_regular_path), b"fn main() {}\n".to_vec());
            state.submodule_diffs.insert(
                repo_path(deleted_submodule_path),
                SubmoduleDiffContent {
                    head: Some(format!("Subproject commit {deleted_submodule_sha}\n")),
                    index: Some(format!("Subproject commit {deleted_submodule_sha}\n")),
                    worktree: None,
                },
            );
        })
        .expect("fake repository should exist");
        cx.run_until_parked();

        let deleted_regular_entry = GitStatusEntry {
            repo_path: repo_path(deleted_regular_path),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Deleted,
            }
            .into(),
            staging: StageStatus::Unstaged,
            diff_stat: None,
        };
        let _deleted_regular_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    deleted_regular_entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace_handle.clone(),
                    window,
                    cx,
                )
            })
            .await
            .expect("opening solo diff for deleted regular file should succeed");
        cx.run_until_parked();

        fs.with_git_state(Path::new(path!("/project/.git")), false, |state| {
            assert!(
                !state
                    .load_submodule_diff_calls
                    .contains(&repo_path(deleted_regular_path)),
                "deleted regular files should not invoke load_submodule_diff"
            );
        })
        .expect("fake repository should exist");

        let deleted_submodule_entry = GitStatusEntry {
            repo_path: repo_path(deleted_submodule_path),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Deleted,
            }
            .into(),
            staging: StageStatus::Unstaged,
            diff_stat: None,
        };
        let deleted_submodule_view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    deleted_submodule_entry,
                    repository,
                    DiffBase::Head,
                    workspace_handle,
                    window,
                    cx,
                )
            })
            .await
            .expect("opening solo diff for deleted submodule should succeed");
        cx.run_until_parked();

        let expected_deleted_head = format!("Subproject commit {deleted_submodule_sha}\n");
        deleted_submodule_view.read_with(cx, |view, cx| {
            assert!(view.loaded_diff_buffer.is_submodule);
            assert_eq!(view.loaded_diff_buffer.display_buffer.read(cx).text(), "");
            assert_eq!(
                view.loaded_diff_buffer
                    .diff
                    .read(cx)
                    .base_text_string(cx)
                    .as_deref(),
                Some(expected_deleted_head.as_str())
            );
            assert!(view.editor.read(cx).rhs_editor().read(cx).read_only(cx));
        });
    }
}

fn diff_base_label(diff_base: &DiffBase) -> &'static str {
    match diff_base {
        DiffBase::Head | DiffBase::Merge { .. } => "Uncommitted",
        DiffBase::Index => "Unstaged",
        DiffBase::Staged => "Staged",
    }
}

fn render_diff_base_picker(solo_diff: &Entity<SoloDiffView>, cx: &App) -> impl IntoElement {
    let selected_diff_base = solo_diff.read(cx).diff_base.clone();
    let solo_diff = solo_diff.downgrade();
    PopoverMenu::new("solo-diff-base-picker")
        .menu(move |window, cx| {
            let solo_diff = solo_diff.upgrade()?;
            let (selected_diff_base, stage_status) = {
                let solo_diff = solo_diff.read(cx);
                let stage_status = solo_diff
                    .repository
                    .read(cx)
                    .status_for_path(&solo_diff.repo_path)
                    .map(|entry| entry.status.staging());
                (solo_diff.diff_base.clone(), stage_status)
            };
            Some(ContextMenu::build(window, cx, move |mut menu, _, _| {
                for diff_base in [DiffBase::Head, DiffBase::Index, DiffBase::Staged] {
                    let has_changes = stage_status.is_some_and(|stage_status| match diff_base {
                        DiffBase::Index => stage_status.has_unstaged(),
                        DiffBase::Staged => stage_status.has_staged(),
                        DiffBase::Head | DiffBase::Merge { .. } => true,
                    });
                    let is_selected = diff_base == selected_diff_base;
                    let solo_diff = solo_diff.clone();
                    menu = menu.toggleable_entry_disabled_when(
                        diff_base_label(&diff_base),
                        is_selected,
                        !is_selected && !has_changes,
                        IconPosition::Start,
                        None,
                        move |window, cx| {
                            SoloDiffView::switch_diff_base(
                                &solo_diff,
                                diff_base.clone(),
                                window,
                                cx,
                            );
                        },
                    );
                }
                menu
            }))
        })
        .trigger_with_tooltip(
            Button::new("solo-diff-base", diff_base_label(&selected_diff_base)).end_icon(
                Icon::new(IconName::ChevronDown)
                    .size(IconSize::XSmall)
                    .color(Color::Muted),
            ),
            Tooltip::text("Select Diff Base"),
        )
}

impl Render for SoloDiffGitToolbar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(solo_diff) = self.solo_diff() else {
            return gpui::Empty.into_any_element();
        };

        let focus_handle = solo_diff.focus_handle(cx);
        let diff_base_picker = render_diff_base_picker(&solo_diff, cx);
        let solo_diff = solo_diff.read(cx);
        let button_states = solo_diff.button_states(cx);
        let status_entry = solo_diff
            .repository
            .read(cx)
            .status_for_path(&solo_diff.repo_path);
        let diff_stat = status_entry.and_then(|entry| match solo_diff.diff_base {
            DiffBase::Staged => entry.staged_diff_stat,
            DiffBase::Index => entry.unstaged_diff_stat,
            _ => entry.diff_stat,
        });
        h_flex()
            .my_neg_1()
            .py_1()
            .gap_1p5()
            .flex_wrap()
            .justify_between()
            .children(diff_stat.map(|stat| {
                DiffStat::new("solo-diff-stat", stat.added as usize, stat.deleted as usize)
            }))
            .child(Divider::vertical().ml_1())
            .child(diff_base_picker)
            .child(Divider::vertical())
            .child(
                h_group_sm()
                    .child(
                        IconButton::new("up", IconName::ArrowUp)
                            .icon_size(IconSize::Small)
                            .disabled(!button_states.prev_next)
                            .tooltip(Tooltip::for_action_title_in(
                                "Go to Previous Hunk",
                                &GoToPreviousHunk,
                                &focus_handle,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dispatch_action(&GoToPreviousHunk, window, cx)
                            })),
                    )
                    .child(
                        IconButton::new("down", IconName::ArrowDown)
                            .icon_size(IconSize::Small)
                            .disabled(!button_states.prev_next)
                            .tooltip(Tooltip::for_action_title_in(
                                "Go to Next Hunk",
                                &GoToHunk,
                                &focus_handle,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dispatch_action(&GoToHunk, window, cx)
                            })),
                    ),
            )
            .child(Divider::vertical())
            .child(
                h_group_sm()
                    .when(button_states.selection, |el| {
                        el.child(
                            Button::new("stage", "Toggle Staged")
                                .disabled(!button_states.stage && !button_states.unstage)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Toggle Staged",
                                    &ToggleStaged,
                                    &focus_handle,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&ToggleStaged, window, cx)
                                })),
                        )
                    })
                    .when(!button_states.selection, |el| {
                        el.child(
                            Button::new("stage", "Stage")
                                .disabled(!button_states.stage)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Stage and Go to Next Hunk",
                                    &StageAndNext,
                                    &focus_handle,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&StageAndNext, window, cx)
                                })),
                        )
                        .child(
                            Button::new("unstage", "Unstage")
                                .disabled(!button_states.unstage)
                                .tooltip(Tooltip::for_action_title_in(
                                    "Unstage and Go to Next Hunk",
                                    &UnstageAndNext,
                                    &focus_handle,
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dispatch_action(&UnstageAndNext, window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("restore", "Restore")
                            .tooltip(Tooltip::for_action_title_in(
                                "Restore selected hunk",
                                &Restore,
                                &focus_handle,
                            ))
                            .disabled(!button_states.restore)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.dispatch_action(&Restore, window, cx)
                            })),
                    ),
            )
            .child(Divider::vertical())
            .child(h_group_sm().child(if button_states.show_stage_file {
                Button::new("stage-file", "Stage All")
                    .width(rems_from_px(80_f32))
                    .disabled(!button_states.file_action_enabled)
                    .tooltip(Tooltip::for_action_title_in(
                        "Stage All",
                        &StageFile,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.stage_file(window, cx)))
            } else {
                Button::new("unstage-file", "Unstage All")
                    .width(rems_from_px(80_f32))
                    .disabled(!button_states.file_action_enabled)
                    .tooltip(Tooltip::for_action_title_in(
                        "Unstage All",
                        &UnstageFile,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.unstage_file(window, cx)))
            }))
            .child(Divider::vertical())
            .child(
                Button::new("commit", "Commit")
                    .tooltip(Tooltip::for_action_title_in(
                        "Commit",
                        &Commit,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.dispatch_action(&Commit, window, cx);
                    })),
            )
            .into_any_element()
    }
}
