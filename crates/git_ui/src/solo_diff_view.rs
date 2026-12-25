use crate::{
    git_panel::GitStatusEntry, git_panel_settings::GitPanelSettings, git_status_icon,
    staged_diff::StagedDiffHunkRenderer, unstaged_diff::UnstagedDiffHunkRenderer,
};
use anyhow::{Context as _, Result};
use buffer_diff::{DiffHunkSecondaryStatus, WhitespaceDiffFilter};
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
use language::{
    Anchor, Buffer, HighlightedText, OffsetRangeExt as _, Point,
    language_settings::WhitespaceDiffMode,
};
use multi_buffer::{MultiBuffer, PathKey, excerpt_context_lines};
use project::{
    Project, ProjectPath,
    git_store::{
        Repository, RepositoryId,
        diff_buffer_list::{DiffBase, LoadedDiffBuffer},
    },
};
use settings::{Settings, SettingsStore, StatusStyle};
use std::{
    any::{Any, TypeId},
    ops::Range,
    sync::Arc,
};
use ui::{ButtonLike, ContextMenu, DiffStat, Divider, PopoverMenu, Tooltip, prelude::*};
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
    last_whitespace_diff_mode: WhitespaceDiffMode,
    had_visible_hunks: bool,
    /// Set while a refresh that was to replace the excerpts kept a file's unsaved rows instead, so
    /// the next refresh that has ranges replaces them rather than merging into those rows.
    skipped_excerpt_reset: bool,
    _diff_subscription: Subscription,
    _settings_subscription: Subscription,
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
        let repo_path = entry.repo_path;
        window.spawn(cx, async move |cx| {
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_buffer(project_path.clone(), cx)
                })
                .await?;
            let loaded_diff_buffer =
                Self::buffer_diff_for_diff_base(&project, buffer, &diff_base, cx).await?;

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
        let mut skipped_excerpt_reset = false;
        let multibuffer = cx.new(|cx| {
            let (multibuffer, kept_unsaved_rows) = Self::build_multibuffer(
                loaded_diff_buffer.main_buffer.clone(),
                loaded_diff_buffer.display_buffer.clone(),
                loaded_diff_buffer.diff.clone(),
                showing_full_file,
                cx,
            );
            skipped_excerpt_reset = kept_unsaved_rows;
            multibuffer
        });
        let is_read_only = diff_base == DiffBase::Staged;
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

        let (last_whitespace_diff_mode, had_visible_hunks, diff_subscription) =
            Self::subscribe_to_diff(
                &loaded_diff_buffer.diff,
                WhitespaceDiffFilter::FollowSettings,
                cx,
            );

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
            last_whitespace_diff_mode,
            had_visible_hunks,
            skipped_excerpt_reset,
            _diff_subscription: diff_subscription,
            _settings_subscription: settings_subscription,
        }
    }

    fn build_multibuffer(
        worktree_buffer: Entity<Buffer>,
        display_buffer: Entity<Buffer>,
        diff: Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        cx: &mut Context<MultiBuffer>,
    ) -> (MultiBuffer, bool) {
        let (ranges, context_line_count, kept_unsaved_rows) = Self::excerpt_ranges_for_new_diff(
            &display_buffer,
            &diff,
            showing_full_file,
            WhitespaceDiffFilter::FollowSettings,
            cx,
        );

        // The capability comes from the worktree buffer rather than the display
        // buffer, so that a view opened on the read-only index buffer can become
        // editable when switched to another diff base.
        // If the worktree buffer's capability changes while the staged diff is
        // shown, the multibuffer does not pick that up, since that buffer is
        // not one of its excerpts at the time. Known limitation but feels
        // unlikely to be hit.
        let mut multibuffer = MultiBuffer::without_headers(worktree_buffer.read(cx).capability());
        multibuffer.set_diff_for_path(PathKey::for_buffer(&display_buffer, cx), diff.clone(), cx);
        multibuffer.set_excerpts_for_buffer(display_buffer, ranges, context_line_count, cx);
        multibuffer.add_diff(diff, cx);
        (multibuffer, kept_unsaved_rows)
    }

    /// The excerpt ranges for a diff the view has no excerpts of yet. The excerpts hold the file's
    /// buffer in this view's Save, so when the view shows none of a file's unsaved edits, the
    /// ranges cover its unfiltered changes instead, and the flag says the next refresh with
    /// ranges must replace them.
    fn excerpt_ranges_for_new_diff(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> (Vec<Range<Point>>, u32, bool) {
        let (ranges, context_line_count) =
            Self::excerpt_ranges(buffer, diff, showing_full_file, filter, cx);
        if ranges.is_empty() && buffer.read(cx).is_dirty() {
            let unfiltered_ranges =
                Self::hunk_ranges(buffer, diff, WhitespaceDiffFilter::Disabled, cx);
            (unfiltered_ranges, context_line_count, true)
        } else {
            (ranges, context_line_count, false)
        }
    }

    fn excerpt_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        showing_full_file: bool,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> (Vec<Range<Point>>, u32) {
        if showing_full_file {
            (vec![Point::zero()..buffer.read(cx).max_point()], 0)
        } else {
            (
                Self::hunk_ranges(buffer, diff, filter, cx),
                excerpt_context_lines(cx),
            )
        }
    }

    fn hunk_ranges(
        buffer: &Entity<Buffer>,
        diff: &Entity<buffer_diff::BufferDiff>,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> Vec<Range<Point>> {
        let buffer = buffer.read(cx);
        diff.read(cx)
            .snapshot(cx)
            .view(filter)
            .hunks_intersecting_range(
                Anchor::min_for_buffer(buffer.remote_id())
                    ..Anchor::max_for_buffer(buffer.remote_id()),
                buffer,
            )
            .map(|diff_hunk| diff_hunk.buffer_range.to_point(buffer))
            .collect()
    }

    fn refresh_excerpts(
        &mut self,
        showing_full_file: bool,
        reset_excerpts: bool,
        cx: &mut Context<Self>,
    ) {
        let display_buffer = self.loaded_diff_buffer.display_buffer.clone();
        let diff = self.loaded_diff_buffer.diff.clone();
        let filter = self.editor.read(cx).whitespace_diff_filter();
        let (ranges, context_line_count) =
            Self::excerpt_ranges(&display_buffer, &diff, showing_full_file, filter, cx);
        // The excerpts hold the file's buffer in this view's Save, so a file with unsaved edits
        // keeps its rows while the view shows none of its changes.
        let keeps_unsaved_rows = ranges.is_empty() && display_buffer.read(cx).is_dirty();
        let reset_excerpts = reset_excerpts || self.skipped_excerpt_reset;
        self.skipped_excerpt_reset = keeps_unsaved_rows && reset_excerpts;

        self.editor.update(cx, |editor, cx| {
            if !keeps_unsaved_rows {
                let path = PathKey::for_buffer(&display_buffer, cx);
                // Clearing the excerpts first makes the ranges replace them rather
                // than merge with them.
                if reset_excerpts && !ranges.is_empty() {
                    editor.update_excerpts_for_path(
                        path.clone(),
                        display_buffer.clone(),
                        [],
                        context_line_count,
                        diff.clone(),
                        cx,
                    );
                }
                editor.update_excerpts_for_path(
                    path,
                    display_buffer,
                    ranges,
                    context_line_count,
                    diff,
                    cx,
                );
            }
            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_allow_git_diff_scrollbar_markers(showing_full_file, cx);
            });
        });
    }

    fn set_showing_full_file(&mut self, showing_full_file: bool, cx: &mut Context<Self>) {
        if self.showing_full_file == showing_full_file {
            return;
        }

        self.refresh_excerpts(showing_full_file, true, cx);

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
            // The staged view is read-only, so restoring its hunks is a no-op.
            restore: (stage || unstage) && self.diff_base != DiffBase::Staged,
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
        let previous_path = PathKey::for_buffer(&self.loaded_diff_buffer.display_buffer, cx);
        let display_buffer = loaded_diff_buffer.display_buffer.clone();
        let diff = loaded_diff_buffer.diff.clone();
        let filter = self.editor.read(cx).whitespace_diff_filter();
        let (ranges, context_line_count, kept_unsaved_rows) = Self::excerpt_ranges_for_new_diff(
            &display_buffer,
            &diff,
            self.showing_full_file,
            filter,
            cx,
        );
        let renderer = Self::diff_hunk_renderer_for_diff_base(&diff_base);
        let is_read_only = diff_base == DiffBase::Staged;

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

        let (last_whitespace_diff_mode, had_visible_hunks, diff_subscription) =
            Self::subscribe_to_diff(&loaded_diff_buffer.diff, filter, cx);
        self.diff_base = diff_base;
        self.loaded_diff_buffer = loaded_diff_buffer;
        self.last_whitespace_diff_mode = last_whitespace_diff_mode;
        self.had_visible_hunks = had_visible_hunks;
        self.skipped_excerpt_reset = kept_unsaved_rows;
        self._diff_subscription = diff_subscription;

        cx.notify();
    }

    fn subscribe_to_diff(
        diff: &Entity<buffer_diff::BufferDiff>,
        filter: WhitespaceDiffFilter,
        cx: &mut Context<Self>,
    ) -> (WhitespaceDiffMode, bool, Subscription) {
        let (last_whitespace_diff_mode, had_visible_hunks) = {
            let snapshot = diff.read(cx).snapshot(cx);
            let view = snapshot.view(filter);
            (view.mode(), !view.is_empty())
        };
        let subscription = cx.subscribe(diff, |this, diff, event, cx| {
            if matches!(
                event,
                buffer_diff::BufferDiffEvent::DiffChanged(_)
                    | buffer_diff::BufferDiffEvent::ViewerWhitespaceFilterChanged
            ) {
                let snapshot = diff.read(cx).snapshot(cx);
                let filter = this.editor.read(cx).whitespace_diff_filter();
                let view = snapshot.view(filter);
                let next_whitespace_diff_mode = view.mode();
                let has_visible_hunks = !view.is_empty();
                let should_refresh = !this.showing_full_file
                    && (next_whitespace_diff_mode != this.last_whitespace_diff_mode
                        || has_visible_hunks != this.had_visible_hunks);
                this.last_whitespace_diff_mode = next_whitespace_diff_mode;
                this.had_visible_hunks = has_visible_hunks;
                if should_refresh {
                    this.refresh_excerpts(false, false, cx);
                }
                cx.notify();
            }
        });
        (last_whitespace_diff_mode, had_visible_hunks, subscription)
    }

    /// Loads the diff for the given [`DiffBase`] and, once ready, applies it to
    /// this view.
    fn load_diff_base(&mut self, diff_base: DiffBase, window: &mut Window, cx: &mut Context<Self>) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };

        let project = workspace.read(cx).project().clone();
        let buffer = self.loaded_diff_buffer.main_buffer.clone();
        let workspace = self.workspace.clone();
        let diff_base_clone = diff_base.clone();
        let task = cx.spawn_in(window, async move |solo_diff_view, cx| {
            let loaded_diff_buffer =
                Self::buffer_diff_for_diff_base(&project, buffer, &diff_base_clone, cx)
                    .await
                    .notify_workspace_async_err(workspace, cx);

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

    fn multibuffer<'a>(&self, cx: &'a App) -> &'a Entity<MultiBuffer> {
        self.editor.read(cx).rhs_editor().read(cx).buffer()
    }

    pub(crate) fn is_whitespace_filtering_active(&self, cx: &App) -> bool {
        self.multibuffer(cx).read(cx).hides_whitespace_changes(cx)
    }

    pub(crate) fn toolbar_diff_stat(&self, cx: &App) -> Option<(usize, usize)> {
        if self.is_whitespace_filtering_active(cx) {
            let (added, deleted) = self
                .loaded_diff_buffer
                .diff
                .read(cx)
                .snapshot(cx)
                .view(self.editor.read(cx).whitespace_diff_filter())
                .changed_row_counts();
            ((added, deleted) != (0, 0)).then_some((added as usize, deleted as usize))
        } else {
            self.repository
                .read(cx)
                .status_for_path(&self.repo_path)
                .and_then(|entry| match self.diff_base {
                    DiffBase::Staged => entry.staged_diff_stat,
                    DiffBase::Index => entry.unstaged_diff_stat,
                    _ => entry.diff_stat,
                })
                .map(|stat| (stat.added as usize, stat.deleted as usize))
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let multibuffer = self.multibuffer(cx).read(cx);
        // A full-file view's multibuffer is never empty, which `hides_every_change` requires.
        let hides_every_change = if self.showing_full_file {
            let filter = multibuffer.whitespace_diff_filter();
            multibuffer.path_diffs().any(|diff| {
                let snapshot = diff.read(cx).snapshot(cx);
                !snapshot.is_empty() && snapshot.view(filter).is_empty()
            })
        } else {
            multibuffer.hides_every_change(cx)
        };
        if !hides_every_change {
            return self.editor.clone().into_any_element();
        }
        if !self.showing_full_file {
            return crate::hidden_whitespace_notice(&self.editor, cx)
                .bg(cx.theme().colors().editor_background)
                .size_full()
                .into_any_element();
        }
        v_flex()
            .size_full()
            .child(
                h_flex()
                    .debug_selector(|| "full-file-hidden-notice".into())
                    .flex_wrap()
                    .px_2()
                    .py_1()
                    .gap_x_2()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        div().min_w_0().max_w_full().child(
                            Label::new(crate::HIDDEN_WHITESPACE_MESSAGE).color(Color::Muted),
                        ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .max_w_full()
                            .debug_selector(|| "full-file-show-all-changes".into())
                            .child(
                                // A Button's fixed-height label does not shrink or wrap in a
                                // pane narrower than its text.
                                ButtonLike::new("show-all-changes")
                                    .auto_height()
                                    .tab_index(0isize)
                                    .aria_label("Show All Changes")
                                    .on_click({
                                        let editor = self.editor.clone();
                                        move |_, _, cx| crate::show_all_changes(&editor, cx)
                                    })
                                    .child(div().min_w_0().child(Label::new("Show All Changes"))),
                            ),
                    ),
            )
            .child(div().flex_grow(1.).child(self.editor.clone()))
            .into_any_element()
    }
}

pub struct SoloDiffStyleToolbar {
    solo_diff: Option<WeakEntity<SoloDiffView>>,
}

pub struct SoloDiffGitToolbar {
    solo_diff: Option<WeakEntity<SoloDiffView>>,
    _solo_diff_subscription: Option<Subscription>,
}

impl SoloDiffStyleToolbar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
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
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
        Self {
            solo_diff: None,
            _solo_diff_subscription: None,
        }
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
        if let Some(solo_diff) = self.solo_diff() {
            self._solo_diff_subscription = Some(cx.observe(&solo_diff, |_, _, cx| cx.notify()));
            ToolbarItemLocation::PrimaryRight
        } else {
            self._solo_diff_subscription = None;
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
            cx.new(|cx| SoloDiffView::build_multibuffer(buffer.clone(), buffer, diff, false, cx).0);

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

    /// Switching Solo Diff to another base stops applying the view's
    /// whitespace mode to the diff it showed before. An open editor keeps that
    /// diff alive, and it would otherwise compute the mode on every edit.
    #[gpui::test]
    async fn test_switching_base_releases_the_previous_diffs_whitespace_mode(
        cx: &mut TestAppContext,
    ) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "ws.rs": "fn  ws() {}\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("ws.rs", "fn ws() {}\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("ws.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let (head_diff, buffer) = view.read_with(cx, |view, _| {
            (
                view.loaded_diff_buffer.diff.clone(),
                view.loaded_diff_buffer.main_buffer.clone(),
            )
        });
        let trim = WhitespaceDiffFilter::Override(WhitespaceDiffMode::TrimWhitespace);
        view.update(cx, |view, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.set_whitespace_diff_mode(WhitespaceDiffMode::TrimWhitespace, cx);
            });
        });
        cx.run_until_parked();
        assert!(
            head_diff.read_with(cx, |diff, cx| diff
                .snapshot(cx)
                .view(trim)
                .has_requested_mode()),
            "the view's mode reaches the diff it shows"
        );

        cx.update(|window, cx| {
            SoloDiffView::switch_diff_base(&view, DiffBase::Index, window, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| assert_eq!(view.diff_base, DiffBase::Index));
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(0..0, "// edited\n")], None, cx);
        });
        cx.run_until_parked();
        assert!(
            !head_diff.read_with(cx, |diff, cx| diff
                .snapshot(cx)
                .view(trim)
                .has_requested_mode()),
            "the diff the view switched away from no longer computes its mode"
        );
    }

    /// Closing a diff view whose toolbar was drawn releases its editor. The
    /// whitespace menu's handle lives in that editor and keeps the menu it
    /// draws, so the menu must not hold the editor in turn.
    #[gpui::test]
    async fn test_closing_a_drawn_diff_view_releases_its_editor(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                "value.rs": "fn value() -> u8 { 2 }\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("value.rs", "fn value() -> u8 { 1 }\n".into())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("value.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        workspace.update_in(cx, |workspace, window, cx| {
            let style_toolbar = cx.new(SoloDiffStyleToolbar::new);
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    toolbar.add_item(style_toolbar, window, cx);
                });
            });
        });
        cx.run_until_parked();
        let editor = view.read_with(cx, |view, _| view.editor.downgrade());
        drop(view);

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.close_active_item(&Default::default(), window, cx)
                })
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(
            editor.upgrade().is_none(),
            "the closed view's editor is released"
        );
    }

    /// With no whitespace filtering, Changes Only shows both of a 100-row file's distant changes
    /// and none of the unchanged rows between them. The test reads the shown text, so it does not
    /// count the excerpts that carry those changes.
    #[gpui::test]
    async fn test_changes_only_shows_both_distant_changes_with_no_whitespace_filter(
        cx: &mut TestAppContext,
    ) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });

        let head: String = (0..100)
            .map(|row| format!("line {row}\n"))
            .collect::<Vec<_>>()
            .concat();
        let worktree: String = (0..100)
            .map(|row| match row {
                9 => format!("line {row} changed near the top\n"),
                89 => format!("line {row} changed near the bottom\n"),
                _ => format!("line {row}\n"),
            })
            .collect::<Vec<_>>()
            .concat();

        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({ ".git": {}, "long.rs": worktree }),
        )
        .await;
        fs.set_head_and_index_for_repo(Path::new(path!("/project/.git")), &[("long.rs", head)]);
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("long.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&view);

        let (filter, text) = view.read_with(cx, |view, cx| {
            let editor = view.editor.read(cx);
            (
                editor.whitespace_diff_filter(),
                editor.rhs_editor().read(cx).text(cx),
            )
        });
        assert_eq!(
            filter,
            WhitespaceDiffFilter::FollowSettings,
            "no view overrides the mode, and the settings leave it off"
        );
        assert!(
            text.contains("line 9 changed near the top"),
            "the change near line 10 has an excerpt"
        );
        assert!(
            text.contains("line 89 changed near the bottom"),
            "the change near line 90 has an excerpt of its own"
        );
        assert!(
            !text.contains("line 50\n"),
            "Changes Only shows no excerpt around the unchanged middle"
        );
    }

    /// Restoring the last change of a file in Changes Only leaves unsaved
    /// edits, which the view's Save must still write.
    #[gpui::test]
    async fn test_changes_only_saves_a_file_whose_last_change_was_restored(
        cx: &mut TestAppContext,
    ) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use std::path::Path;
        use util::path;
        use workspace::{MultiWorkspace, SaveIntent};

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({ ".git": {}, "one.txt": "two\n" }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("one.txt", "one\n".into())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("one.txt"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&view);

        cx.dispatch_action(Restore);
        cx.run_until_parked();
        let buffer = view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        assert_eq!(
            buffer.read_with(cx, |buffer, _| (buffer.text(), buffer.is_dirty())),
            ("one\n".to_string(), true),
            "Restore put back the HEAD text without saving it"
        );

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(fs.read_file_sync(path!("/project/one.txt")).unwrap()).unwrap(),
            "one\n",
            "Save did not write the restored file"
        );
    }

    /// A file whose unsaved edits the project's whitespace setting hides keeps its rows when Show
    /// Full File is switched on and back off, so the view's Save still writes it.
    #[gpui::test]
    async fn test_save_after_full_file_toggle_writes_hidden_unsaved_edits(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use std::path::Path;
        use util::path;
        use workspace::{MultiWorkspace, SaveIntent};

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": r#"{"whitespace_diff_mode": "ignore_whitespace"}"# },
                "one.txt": "two\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[("one.txt", "one\n".into())],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("one.txt"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&view);

        let buffer = view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        // The hidden edit indents the line, since Save removes trailing whitespace by default.
        buffer.update(cx, |buffer, cx| buffer.set_text("  one\n", cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.set_showing_full_file(true, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.set_showing_full_file(false, cx));
        cx.run_until_parked();

        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            String::from_utf8(fs.read_file_sync(path!("/project/one.txt")).unwrap()).unwrap(),
            "  one\n",
            "Save did not write the file's hidden unsaved edits"
        );
    }

    #[gpui::test]
    async fn test_save_hidden_unsaved_edits_on_open(cx: &mut TestAppContext) {
        assert_saves_hidden_unsaved_edits(cx, DiffBase::Head).await;
    }

    #[gpui::test]
    async fn test_save_hidden_unsaved_edits_after_switching_base(cx: &mut TestAppContext) {
        assert_saves_hidden_unsaved_edits(cx, DiffBase::Index).await;
    }

    async fn assert_saves_hidden_unsaved_edits(cx: &mut TestAppContext, save_base: DiffBase) {
        use crate::{project_diff::ProjectDiff, unstaged_diff::UnstagedDiff};
        use buffer_diff::BufferDiffEvent;
        use git::repository::repo_path;
        use gpui::UpdateGlobal as _;
        use project::git_store::{GitStoreEvent, RepositoryEvent};
        use util::{command::new_std_command, test::TempTree};
        use workspace::{MultiWorkspace, SaveIntent};

        init_test(cx);
        cx.executor().allow_parking();
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::IgnoreWhitespace);
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });

        let fixture = TempTree::new(serde_json::json!({
            ".git": {},
            "service.txt": "workers = 2\n",
        }));
        let file = fixture.path().join("service.txt");
        #[allow(clippy::disallowed_methods)]
        let git = |arguments: &[&str]| {
            let output = new_std_command("git")
                .current_dir(fixture.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "")
                .env_remove("GIT_AUTHOR_NAME")
                .env_remove("GIT_AUTHOR_EMAIL")
                .env_remove("GIT_COMMITTER_NAME")
                .env_remove("GIT_COMMITTER_EMAIL")
                .args(["-c", "user.name=Zed Test", "-c", "user.email=test@zed.dev"])
                .args(arguments)
                .output()
                .expect("run Git in the disposable repository");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["add", "service.txt"]);
        git(&["commit", "-m", "Set the worker count"]);
        let (on_disk_text, unsaved_text) = if save_base == DiffBase::Index {
            // Only the new base hides the edit: HEAD and the index have different worker counts.
            std::fs::write(&file, "workers = 4\n").expect("write the staged version");
            git(&["add", "service.txt"]);
            ("  workers = 4\n", "    workers = 4\n")
        } else {
            ("  workers = 2\n", "    workers = 2\n")
        };
        std::fs::write(&file, on_disk_text).expect("write the worktree version");

        let fs = fs::RealFs::new(None, cx.executor());
        cx.update(|cx| <dyn project::Fs>::set_global(fs.clone(), cx));
        let project = Project::test(fs, [fixture.path()], cx).await;
        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        if git_store.read_with(cx, |store, _| store.active_repository().is_none()) {
            let (send, receive) = futures::channel::oneshot::channel();
            let mut send = Some(send);
            let _subscription = cx.update(|cx| {
                cx.subscribe(&git_store, move |_, event, _| {
                    if matches!(event, GitStoreEvent::ActiveRepositoryChanged(Some(_)))
                        && let Some(send) = send.take()
                    {
                        send.send(())
                            .expect("the test is waiting for the repository");
                    }
                })
            });
            receive
                .await
                .expect("the Git store selected the repository");
        }
        let repository = git_store.read_with(cx, |store, _| {
            store.active_repository().expect("the test Git repository")
        });
        let repo_path = repo_path("service.txt");
        while repository.read_with(cx, |repository, _| {
            repository.status_for_path(&repo_path).is_none()
        }) {
            repository.next_event::<RepositoryEvent>(cx).await;
        }
        let (entry, project_path) = repository.read_with(cx, |repository, cx| {
            let status = repository
                .status_for_path(&repo_path)
                .expect("the modified file");
            (
                GitStatusEntry {
                    repo_path: repo_path.clone(),
                    staging: status.status.staging(),
                    status: status.status,
                    diff_stat: status.diff_stat,
                },
                repository
                    .repo_path_to_project_path(&repo_path, cx)
                    .expect("the project file"),
            )
        });
        let (multi_workspace, window_cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = multi_workspace.read_with(window_cx, |multi_workspace, _| {
            multi_workspace.workspace().clone()
        });
        workspace
            .update_in(window_cx, |workspace, window, cx| {
                workspace.open_path(project_path, None, true, window, cx)
            })
            .await
            .expect("open the original editor");
        let buffer = workspace.read_with(window_cx, |workspace, cx| {
            workspace
                .active_item_as::<Editor>(cx)
                .expect("the original editor is active")
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .expect("the original editor holds the file buffer")
        });
        buffer.update(window_cx, |buffer, cx| buffer.set_text(unsaved_text, cx));

        // A second view keeps the filtered diff computed. A cold diff first returns exact hunks,
        // which can leave excerpts in Solo Diff even after the mode hides all of the changes.
        let filtered_diff = workspace
            .update_in(window_cx, |workspace, window, cx| {
                let project = workspace.project().clone();
                if save_base == DiffBase::Index {
                    UnstagedDiff::deploy_at(workspace, None, window, cx);
                    project.update(cx, |project, cx| project.open_unstaged_diff(buffer, cx))
                } else {
                    ProjectDiff::deploy_at(workspace, None, window, cx);
                    project.update(cx, |project, cx| project.open_uncommitted_diff(buffer, cx))
                }
            })
            .await
            .expect("the project diff and the Solo Diff share the target base");
        while !filtered_diff.read_with(window_cx, |diff, cx| {
            let snapshot = diff.snapshot(cx);
            let view = snapshot.view(WhitespaceDiffFilter::FollowSettings);
            view.mode() == WhitespaceDiffMode::IgnoreWhitespace && view.is_empty()
        }) {
            filtered_diff.next_event::<BufferDiffEvent>(window_cx).await;
        }
        let view = window_cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .expect("open Solo Diff with Ignore Whitespace already set");
        if save_base == DiffBase::Index {
            assert!(view.read_with(window_cx, |view, cx| view.toolbar_diff_stat(cx).is_some()));
            window_cx.update(|window, cx| {
                SoloDiffView::switch_diff_base(&view, DiffBase::Index, window, cx)
            });
            window_cx
                .condition(&view, |view, _| view.diff_base == DiffBase::Index)
                .await;
        }
        view.read_with(window_cx, |view, cx| {
            assert_eq!(view.diff_base, save_base);
            assert_eq!(
                view.toolbar_diff_stat(cx),
                None,
                "the whitespace mode hides every change"
            );
        });
        assert_eq!(
            std::fs::read_to_string(&file).expect("read before Save"),
            on_disk_text
        );
        workspace
            .update_in(window_cx, |workspace, window, cx| {
                assert_eq!(workspace.active_item_as::<SoloDiffView>(cx), Some(view));
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
            .await
            .expect("Save from the active Solo Diff");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read after Save"),
            unsaved_text,
            "Save should write edits that the whitespace mode hides"
        );
    }

    /// After Show Full File is switched off while a file's unsaved edits are all hidden, the first
    /// change the view shows replaces the whole file with Changes Only's excerpts.
    #[gpui::test]
    async fn test_changes_only_after_full_file_toggle_with_hidden_unsaved_edits(
        cx: &mut TestAppContext,
    ) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });
        let head: String = (0..100)
            .map(|row| format!("line {row}\n"))
            .collect::<Vec<_>>()
            .concat();
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": r#"{"whitespace_diff_mode": "ignore_whitespace"}"# },
                "long.rs": head.clone(),
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(Path::new(path!("/project/.git")), &[("long.rs", head)]);
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("long.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository,
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        cx.focus(&view);

        let buffer = view.read_with(cx, |view, _| view.loaded_diff_buffer.main_buffer.clone());
        let point_after_line_9 = Point::new(9, "line 9".len() as u32);
        buffer.update(cx, |buffer, cx| {
            buffer.edit([(point_after_line_9..point_after_line_9, "  ")], None, cx)
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| view.set_showing_full_file(true, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.set_showing_full_file(false, cx));
        cx.run_until_parked();

        let line_89_end = Point::new(89, "line 89".len() as u32);
        buffer.update(cx, |buffer, cx| {
            buffer.edit(
                [(line_89_end..line_89_end, " changed near the bottom")],
                None,
                cx,
            )
        });
        cx.run_until_parked();

        let text = view.read_with(cx, |view, cx| {
            view.editor.read(cx).rhs_editor().read(cx).text(cx)
        });
        assert!(
            text.contains("line 89 changed near the bottom"),
            "the shown change has an excerpt"
        );
        assert!(
            !text.contains("line 50\n"),
            "Changes Only shows no excerpt around the unchanged middle"
        );
    }

    /// When a project setting hides every change in Changes Only, no file is at the cursor. Cycle
    /// must still start from that setting, and the whitespace menu must check it, rather than the
    /// user default these files do not use.
    #[gpui::test]
    async fn test_hidden_whitespace_view_follows_its_files_mode(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::{UpdateGlobal, VisualTestContext};
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            let key_bindings = settings::KeymapFile::load_asset_allow_partial_failure(
                settings::DEFAULT_KEYMAP_PATH,
                cx,
            )
            .expect("default keymap should load");
            cx.bind_keys(key_bindings);
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });
        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "a.rs": "    fn a() {}  \n",
                "b.rs": "    fn b() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("a.rs", "fn a() {}\n".into()),
                ("b.rs", "fn b() {}\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let style_toolbar = cx.new(SoloDiffStyleToolbar::new);
            workspace.active_pane().update(cx, |pane, cx| {
                pane.toolbar().update(cx, |toolbar, cx| {
                    toolbar.add_item(style_toolbar, window, cx);
                });
            });
        });

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let open = |path: &str, cx: &mut VisualTestContext| {
            let entry = GitStatusEntry {
                repo_path: repo_path(path),
                status: TrackedStatus {
                    index_status: StatusCode::Unmodified,
                    worktree_status: StatusCode::Modified,
                }
                .into(),
                staging: git::status::StageStatus::Unstaged,
                diff_stat: None,
            };
            cx.update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
        };
        let filter = |view: &Entity<SoloDiffView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| view.editor.read(cx).whitespace_diff_filter())
        };

        let view_a = open("a.rs", cx).await.unwrap();
        cx.run_until_parked();
        cx.focus(&view_a);
        assert_eq!(
            view_a.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            None,
            "the project setting hides the only change"
        );
        cx.dispatch_action(editor::CycleWhitespaceDiffMode);
        cx.run_until_parked();
        assert_eq!(
            filter(&view_a, cx),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespaceAndEmptyLines),
            "Cycle moves on from the project's Ignore"
        );

        // Cycle also saved its mode as the user default, which the project
        // setting still overrides for these files.
        let view_b = open("b.rs", cx).await.unwrap();
        cx.run_until_parked();
        cx.focus(&view_b);
        assert_eq!(
            view_b.read_with(cx, |view, cx| view.toolbar_diff_stat(cx)),
            None,
            "the project setting hides the only change"
        );
        cx.dispatch_action(editor::ToggleWhitespaceDiffModeMenu);
        cx.run_until_parked();
        // A popover menu takes focus two frames after it opens, once its deferred draw has linked
        // it into the dispatch tree. With assistive technology on, as in test windows, it opens on
        // its checked entry, which Enter picks.
        for _ in 0..2 {
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        }
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(
            filter(&view_b, cx),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::IgnoreWhitespace),
            "the menu checks the project's Ignore"
        );
    }

    /// With Show Full File on, a project setting that hides the file's only change leaves the
    /// whole file on screen with nothing marked. The view must say so beside the file and offer
    /// Show All Changes, which brings the change back.
    #[gpui::test]
    async fn test_full_file_view_notes_hidden_whitespace_changes(cx: &mut TestAppContext) {
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(true),
                        });
                });
            });
        });
        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "a.rs": "fn first() {}\nfn a() {}  \nfn last() {}\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("a.rs", "fn first() {}\nfn a() {}\nfn last() {}\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("a.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();

        let shown_text = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                view.editor.read(cx).rhs_editor().read(cx).text(cx)
            })
        };
        let editor_state = |cx: &mut gpui::VisualTestContext| {
            view.read_with(cx, |view, cx| {
                let editor = view.editor.read(cx).rhs_editor().read(cx);
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                (
                    editor.visible_line_count(),
                    snapshot
                        .row_infos(MultiBufferRow(1))
                        .next()
                        .and_then(|row| row.diff_status)
                        .map(|status| status.kind),
                )
            })
        };
        let full_text = "fn first() {}\nfn a() {}  \nfn last() {}\n";
        let (visible_lines, changed_row) = editor_state(cx);
        assert_eq!(shown_text(cx), full_text, "the whole file stays visible");
        assert!(
            visible_lines.is_some_and(|lines| lines >= 3.),
            "the editor is drawn tall enough for the file: {visible_lines:?}"
        );
        assert_eq!(changed_row, None, "the hidden change is not marked");
        assert!(
            cx.debug_bounds("full-file-hidden-notice").is_some(),
            "the view says whitespace changes are hidden"
        );
        let wide_button = cx
            .debug_bounds("full-file-show-all-changes")
            .expect("the notice offers Show All Changes");
        let narrow_width = gpui::px(90.);
        cx.simulate_resize(gpui::size(narrow_width, gpui::px(600.)));
        cx.run_until_parked();
        for selector in ["full-file-hidden-notice", "full-file-show-all-changes"] {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} is drawn in a narrow pane"));
            assert!(
                bounds.right() <= narrow_width,
                "{selector} stays inside a {narrow_width:?} pane: {bounds:?}"
            );
        }
        let button = cx
            .debug_bounds("full-file-show-all-changes")
            .expect("the notice offers Show All Changes");
        // The wrapper is capped to the pane whatever its button draws, so its right edge alone
        // cannot show that the label is readable.
        assert!(
            button.size.height > wide_button.size.height,
            "the label wraps instead of being clipped: {wide_button:?} became {button:?}"
        );
        assert!(
            button.size.width > narrow_width / 2.,
            "the button takes its own line: {button:?}"
        );

        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("full-file-hidden-notice").is_none(),
            "the notice goes once every change shows"
        );
        let (visible_lines, changed_row) = editor_state(cx);
        let text_after = shown_text(cx);
        assert!(
            full_text.lines().all(|line| text_after.contains(line)),
            "the file stays visible: {text_after:?}"
        );
        assert!(
            visible_lines.is_some_and(|lines| lines >= 3.),
            "the editor is still drawn: {visible_lines:?}"
        );
        assert!(
            changed_row.is_some(),
            "the whitespace change is marked on its row"
        );
    }

    /// Show All Changes in a split Changes Only view that a project setting left empty must mark
    /// the change it brings back on both sides. The right side once showed the new line as
    /// unchanged text: the view had no excerpt when it took the diff, so the right side never laid
    /// the diff's hunks out over the excerpt added for them.
    #[gpui::test]
    async fn test_showing_hidden_whitespace_changes_marks_both_sides(cx: &mut TestAppContext) {
        use buffer_diff::DiffHunkStatusKind;
        use git::repository::repo_path;
        use git::status::{StatusCode, TrackedStatus};
        use gpui::UpdateGlobal;
        use settings::DiffViewStyle;
        use std::path::Path;
        use util::path;
        use workspace::MultiWorkspace;

        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.editor.diff_view_style = Some(DiffViewStyle::Split);
                    settings.git.get_or_insert_default().file_diff =
                        Some(settings::FileDiffSettingsContent {
                            show_full_file: Some(false),
                        });
                });
            });
        });
        let settings_json = r#"{"whitespace_diff_mode": "ignore_whitespace"}"#;
        let fs = project::FakeFs::new(cx.background_executor.clone());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            serde_json::json!({
                ".git": {},
                ".zed": { "settings.json": settings_json },
                "a.rs": "    fn a() {}  \n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(
            Path::new(path!("/project/.git")),
            &[
                (".zed/settings.json", settings_json.into()),
                ("a.rs", "fn a() {}\n".into()),
            ],
        );
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(cx, |mw, _| mw.workspace().clone());
        cx.run_until_parked();

        let repository = project.read_with(cx, |p, cx| p.active_repository(cx).unwrap());
        let entry = GitStatusEntry {
            repo_path: repo_path("a.rs"),
            status: TrackedStatus {
                index_status: StatusCode::Unmodified,
                worktree_status: StatusCode::Modified,
            }
            .into(),
            staging: git::status::StageStatus::Unstaged,
            diff_stat: None,
        };
        let view = cx
            .update(|window, cx| {
                SoloDiffView::open_or_focus(
                    entry,
                    repository.clone(),
                    DiffBase::Head,
                    workspace.downgrade(),
                    window,
                    cx,
                )
            })
            .await
            .unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |view, cx| view
                .editor
                .read(cx)
                .rhs_editor()
                .read(cx)
                .is_empty(cx)),
            "the project setting hides the only change"
        );

        view.update(cx, |view, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.set_whitespace_diff_mode(WhitespaceDiffMode::None, cx);
            });
        });
        cx.run_until_parked();

        let first_row_status = |editor: &Entity<Editor>, cx: &mut gpui::VisualTestContext| {
            editor.read_with(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let row = snapshot.row_infos(MultiBufferRow(0)).next();
                (
                    snapshot.text(),
                    row.and_then(|row| row.diff_status)
                        .map(|status| status.kind),
                )
            })
        };
        let (rhs_editor, lhs_editor) = view.read_with(cx, |view, cx| {
            let editor = view.editor.read(cx);
            (editor.rhs_editor().clone(), editor.lhs_editor().cloned())
        });
        let lhs_editor = lhs_editor.expect("the view is split");
        assert_eq!(
            first_row_status(&lhs_editor, cx),
            ("fn a() {}\n".to_string(), Some(DiffHunkStatusKind::Deleted)),
        );
        assert_eq!(
            first_row_status(&rhs_editor, cx),
            (
                "    fn a() {}  \n".to_string(),
                Some(DiffHunkStatusKind::Added)
            ),
        );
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
        let whitespace_filtering_active = solo_diff.is_whitespace_filtering_active(cx);
        let diff_stat = solo_diff.toolbar_diff_stat(cx);
        h_flex()
            .my_neg_1()
            .py_1()
            .gap_1p5()
            .flex_wrap()
            .justify_between()
            .children(
                diff_stat.map(|(added, deleted)| DiffStat::new("solo-diff-stat", added, deleted)),
            )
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
                let stage_all_tooltip = if whitespace_filtering_active {
                    "Stage All Changes (Including Filtered Whitespace)"
                } else {
                    "Stage All"
                };
                Button::new("stage-file", "Stage All")
                    .width(rems_from_px(80_f32))
                    .disabled(!button_states.file_action_enabled)
                    .tooltip(Tooltip::for_action_title_in(
                        stage_all_tooltip,
                        &StageFile,
                        &focus_handle,
                    ))
                    .on_click(cx.listener(|this, _, window, cx| this.stage_file(window, cx)))
            } else {
                let unstage_all_tooltip = if whitespace_filtering_active {
                    "Unstage All Changes (Including Filtered Whitespace)"
                } else {
                    "Unstage All"
                };
                Button::new("unstage-file", "Unstage All")
                    .width(rems_from_px(80_f32))
                    .disabled(!button_states.file_action_enabled)
                    .tooltip(Tooltip::for_action_title_in(
                        unstage_all_tooltip,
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
