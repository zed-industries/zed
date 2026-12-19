use anyhow::{Context as _, Result};
use buffer_diff::{BufferDiff, WhitespaceDiffFilter};
use collections::HashMap;
use editor::{
    Addon, Editor, EditorEvent, EditorSettings, HiddenDiffHunkRenderer, MultiBuffer, RowExt,
    SelectionEffects, SplittableEditor,
    display_map::{Block, DisplayRow, ToDisplayPoint},
    hover_markdown_style, multibuffer_context_lines,
    scroll::ScrollAnchor,
};
use futures::{FutureExt as _, future::Shared};
use futures_lite::future::yield_now;
use git::repository::{CommitDetails, RepoPath};
use git::status::{FileStatus, StatusCode, TrackedStatus};
use git::{
    BuildCommitPermalinkParams, GitHostingProviderRegistry, GitRemote, ParsedGitRemote,
    parse_git_remote_url,
};
use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, ClipboardItem, Context, Entity,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement,
    PromptLevel, Render, ScrollHandle, StatefulInteractiveElement as _, Styled, Subscription, Task,
    WeakEntity, Window, actions,
};
use language::{
    Buffer, BufferId, Capability, DiskState, File, LanguageRegistry, LineEnding,
    OffsetRangeExt as _, ReplicaId, Rope, TextBuffer,
    language_settings::{LanguageSettings, WhitespaceDiffMode},
};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use multi_buffer::PathKey;
use project::{
    Project, ProjectPath, WorktreeId,
    git_store::{CommitDiff, CommitFile, Repository, UnshallowState},
};
use settings::{DiffViewStyle, Settings, SettingsStore};
use std::{
    any::{Any, TypeId},
    cell::RefCell,
    ops::ControlFlow,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};
use theme::ActiveTheme;
use ui::{ContextMenu, DiffStat, Disclosure, Divider, Tooltip, WithScrollbar, prelude::*};
use util::{ResultExt, paths::PathStyle, rel_path::RelPath, truncate_and_trailoff};
use workspace::item::TabTooltipContent;
use workspace::{
    Item, ItemHandle, ItemNavHistory, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView,
    Workspace, item::ItemEvent, notifications::NotifyTaskExt, pane::SaveIntent,
    searchable::SearchableItemHandle,
};

use crate::commit_tooltip::CommitAvatar;
use crate::git_panel::GitPanel;

actions!(
    git,
    [
        ApplyCurrentStash,
        PopCurrentStash,
        DropCurrentStash,
        OpenFileAtHead,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|workspace, _: &ApplyCurrentStash, window, cx| {
            CommitView::apply_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &DropCurrentStash, window, cx| {
            CommitView::remove_stash(workspace, window, cx);
        });
        workspace.register_action(|workspace, _: &PopCurrentStash, window, cx| {
            CommitView::pop_stash(workspace, window, cx);
        });
    })
    .detach();
}

pub struct CommitView {
    commit: CommitDetails,
    editor: Entity<SplittableEditor>,
    message: Entity<Markdown>,
    message_expanded: bool,
    message_scroll_handle: ScrollHandle,
    stash: Option<usize>,
    multibuffer: Entity<MultiBuffer>,
    repository: Entity<Repository>,
    project: Entity<Project>,
    workspace: WeakEntity<Workspace>,
    remote: Option<GitRemote>,
    is_shallow_boundary: bool,
    file_filter: Option<RepoPath>,
    reveal_file: Option<RepoPath>,
    loaded_files: Vec<CommitLoadedFile>,
    _settings_subscription: Subscription,
    /// Running recalculations: one over every file after a settings or
    /// whitespace mode change, which replaces them all, then one for each
    /// batch of files that arrives needing one, over those files only.
    _recalculate_diffs_tasks: Vec<Task<()>>,
    _load_diff_task: Task<Result<()>>,
}

#[derive(Clone)]
struct CommitLoadedFile {
    path: PathKey,
    buffer: Entity<Buffer>,
    diff: Entity<BufferDiff>,
    old_text: Option<String>,
    is_binary: bool,
    is_deleted: bool,
    last_whitespace_diff_mode: WhitespaceDiffMode,
    last_word_diff_enabled: bool,
    /// The newest settings recalculation of `diff`, shared by every pane
    /// showing this file: they share the diff, whose `set_base_text` calls
    /// must not overlap.
    recalculation: Rc<RefCell<Option<Shared<Task<()>>>>>,
}

pub(crate) struct GitBlob {
    pub(crate) path: RepoPath,
    pub(crate) worktree_id: WorktreeId,
    pub(crate) is_deleted: bool,
    pub(crate) is_binary: bool,
    pub(crate) display_name: String,
}

pub(crate) fn worktree_id_for_repo_path(
    repository: &Repository,
    project: &Project,
    path: &RepoPath,
    cx: &App,
) -> Option<WorktreeId> {
    repository
        .repo_path_to_project_path(path, cx)
        .map(|project_path| project_path.worktree_id)
        .or_else(|| {
            let (worktree, _) = project.find_worktree(&repository.work_directory_abs_path, cx)?;
            Some(worktree.read(cx).id())
        })
        .or_else(|| {
            project
                .worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).id())
        })
}

struct CommitDiffAddon {
    /// Shared with split panes, which compare it by pointer to learn whether
    /// the pane they follow has new statuses.
    file_statuses: Arc<HashMap<language::BufferId, FileStatus>>,
    commit_view: WeakEntity<CommitView>,
}

impl Addon for CommitDiffAddon {
    fn to_any(&self) -> &dyn std::any::Any {
        self
    }

    fn override_status_for_buffer_id(
        &self,
        buffer_id: language::BufferId,
        _cx: &App,
    ) -> Option<FileStatus> {
        self.file_statuses.get(&buffer_id).copied()
    }

    fn extend_buffer_header_context_menu(
        &self,
        menu: ContextMenu,
        buffer: &language::BufferSnapshot,
        _window: &mut Window,
        cx: &mut App,
    ) -> ContextMenu {
        let file_to_open = buffer.file().and_then(|file| {
            let commit_view = self.commit_view.upgrade()?;
            let commit_view = commit_view.read(cx);
            let project_path = commit_view
                .repository
                .read(cx)
                .repo_path_to_project_path(&RepoPath::from_rel_path(file.path()), cx)?;
            let exists_at_head = commit_view
                .workspace
                .upgrade()?
                .read(cx)
                .project()
                .read(cx)
                .entry_for_path(&project_path, cx)
                .is_some();
            exists_at_head.then(|| file.clone())
        });

        menu.when_some(file_to_open, |menu, file| {
            let commit_view = self.commit_view.clone();
            menu.entry(
                "Open File in Project",
                Some(Box::new(OpenFileAtHead)),
                move |window, cx| {
                    commit_view
                        .update(cx, |view, cx| view.open_file_at_head(&file, window, cx))
                        .log_err();
                },
            )
        })
    }
}

const FILE_NAMESPACE_SORT_PREFIX: u64 = 1;

#[derive(Clone, Default)]
pub struct CommitViewOptions {
    /// The zero-based stash index when displaying a stash instead of a regular
    /// commit.
    pub stash: Option<usize>,
    /// Restricts the displayed diff to this repository-relative file path.
    /// When absent, all files in the commit are displayed.
    pub file_filter: Option<RepoPath>,
    /// Loads this repository-relative file first, places the cursor at its
    /// first excerpt, and reveals its header at the top of the viewport.
    /// Other files remain visible in their normal order, subject to
    /// `file_filter`.
    /// If the file is absent from the displayed diff, normal loading is
    /// unchanged.
    pub reveal_file: Option<RepoPath>,
}

impl CommitView {
    pub fn open(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut App,
    ) {
        Self::open_with_options(commit_sha, repo, workspace, options, false, window, cx)
    }

    pub(crate) fn commit_sha(&self) -> &SharedString {
        &self.commit.sha
    }

    pub(crate) fn repository(&self) -> &Entity<Repository> {
        &self.repository
    }

    fn open_with_options(
        commit_sha: String,
        repo: WeakEntity<Repository>,
        workspace: WeakEntity<Workspace>,
        options: CommitViewOptions,
        ignore_shallow_boundary: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let commit_diff = repo
            .update(cx, |repo, cx| {
                repo.load_commit_diff(commit_sha.clone(), ignore_shallow_boundary, cx)
            })
            .ok();
        let commit_details = repo
            .update(cx, |repo, cx| repo.show_commit(commit_sha.clone(), cx))
            .ok();

        window
            .spawn(cx, async move |cx| {
                let commit_diff = commit_diff?;
                let commit_details = commit_details?;
                let (commit_diff, commit_details) = futures::join!(commit_diff, commit_details);
                let mut commit_diff = commit_diff.log_err()?;
                let commit_details = commit_details.log_err()?;

                // Filter to specific file if requested
                if let Some(ref filter_path) = options.file_filter {
                    commit_diff.files.retain(|f| &f.path == filter_path);
                }

                let repo = repo.upgrade()?;

                workspace
                    .update_in(cx, |workspace, window, cx| {
                        let project = workspace.project();
                        let workspace_entity = cx.entity();
                        let commit_view = cx.new(|cx| {
                            CommitView::new(
                                commit_details,
                                commit_diff,
                                repo,
                                project.clone(),
                                workspace_entity,
                                options,
                                window,
                                cx,
                            )
                        });

                        let pane = workspace.active_pane();
                        pane.update(cx, |pane, cx| {
                            let ix = pane.items().position(|item| {
                                let commit_view = item.downcast::<CommitView>();
                                commit_view
                                    .is_some_and(|view| view.read(cx).commit.sha == commit_sha)
                            });
                            if let Some(ix) = ix {
                                let existing = pane
                                    .items()
                                    .filter_map(|item| item.downcast::<CommitView>())
                                    .find(|view| view.read(cx).commit.sha == commit_sha)
                                    .unwrap();

                                pane.remove_item(existing.item_id(), false, false, window, cx);
                                pane.add_item(
                                    Box::new(commit_view),
                                    true,
                                    true,
                                    Some(ix),
                                    window,
                                    cx,
                                );
                            } else {
                                pane.add_item(Box::new(commit_view), true, true, None, window, cx);
                            }
                        })
                    })
                    .log_err()
            })
            .detach();
    }

    fn new(
        commit: CommitDetails,
        commit_diff: CommitDiff,
        repository: Entity<Repository>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        options: CommitViewOptions,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let CommitViewOptions {
            stash,
            file_filter,
            reveal_file,
        } = options;
        let language_registry = project.read(cx).languages().clone();
        let is_shallow_boundary = commit_diff.is_shallow_boundary;
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });

        let message = cx.new(|cx| {
            Markdown::new(
                commit.message.clone(),
                Some(language_registry.clone()),
                None,
                cx,
            )
        });

        let editor = cx.new(|cx| {
            let editor = SplittableEditor::new(
                EditorSettings::get_global(cx).diff_view_style,
                multibuffer.clone(),
                project.clone(),
                workspace.clone(),
                window,
                cx,
            );
            editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);

            editor.rhs_editor().update(cx, |editor, cx| {
                editor.set_show_bookmarks(false, cx);
                editor.set_show_breakpoints(false, cx);
                editor.set_show_diff_review_button(true, cx);
            });

            editor
        });
        let commit_sha = Arc::<str>::from(commit.sha.as_ref());

        let repository_clone = repository.clone();
        let project_clone = project.clone();
        let reveal_file_clone = reveal_file.clone();
        let mut files = commit_diff.files;
        let commit_view_settings = EditorSettings::get_global(cx).commit_view;
        // A view filtered to a single file is opened to look at that file, so keep it expanded.
        let collapse_files = !commit_view_settings.expand_files && file_filter.is_none();

        let load_diff_task = cx.spawn_in(window, async move |this, cx| {
            let mut file_statuses: HashMap<language::BufferId, FileStatus> = HashMap::default();

            // In case there's a file we should scroll to, i.e.,
            // `CommitViewOptions::reveal_file` is set, we'll append that file
            // first and immediately set the scroll anchor to its buffer
            // header.
            let target_file = reveal_file_clone
                .as_ref()
                .and_then(|target_path| files.iter().position(|file| &file.path == target_path))
                .map(|index| files.remove(index));

            if let Some(file) = target_file {
                let is_binary = file.is_binary;
                let (buffer_id, file_status) = Self::append_commit_file(
                    &this,
                    file,
                    &repository_clone,
                    &project_clone,
                    &commit_sha,
                    &language_registry,
                    // We'll only want to collapse the target file if it is a
                    // binary file, otherwise we'll always want it expanded,
                    // regardless of the `CommitView` settings.
                    is_binary,
                    cx,
                )
                .await?;

                file_statuses.insert(buffer_id, file_status);

                // Establish the scroll anchor before inserting files that may
                // end up being sorted before it.
                this.update_in(cx, |this, window, cx| {
                    this.reveal_first_file(buffer_id, window, cx);
                })?;
            }

            for file in files {
                let is_binary = file.is_binary;
                let (buffer_id, file_status) = Self::append_commit_file(
                    &this,
                    file,
                    &repository_clone,
                    &project_clone,
                    &commit_sha,
                    &language_registry,
                    is_binary || collapse_files,
                    cx,
                )
                .await?;

                file_statuses.insert(buffer_id, file_status);
            }

            this.update_in(cx, |this, _window, cx| {
                let commit_view = cx.weak_entity();

                this.editor.update(cx, |editor, cx| {
                    editor.rhs_editor().update(cx, |editor, _cx| {
                        editor.register_addon(CommitDiffAddon {
                            file_statuses: Arc::new(file_statuses),
                            commit_view,
                        });
                    });
                });
                cx.notify();
            })?;

            anyhow::Ok(())
        });

        let snapshot = repository.read(cx).snapshot();
        let remote_url = snapshot
            .remote_upstream_url
            .as_ref()
            .or(snapshot.remote_origin_url.as_ref());

        let remote = remote_url.and_then(|url| {
            let provider_registry = GitHostingProviderRegistry::default_global(cx);
            parse_git_remote_url(provider_registry, url).map(|(host, parsed)| GitRemote {
                host,
                owner: parsed.owner.into(),
                repo: parsed.repo.into(),
            })
        });

        let settings_subscription = Self::observe_settings(&editor, cx);

        Self {
            commit,
            editor,
            message,
            message_expanded: commit_view_settings.expand_description,
            message_scroll_handle: ScrollHandle::new(),
            multibuffer,
            stash,
            repository,
            project,
            workspace: workspace.downgrade(),
            remote,
            is_shallow_boundary,
            file_filter,
            reveal_file,
            loaded_files: Vec::new(),
            _settings_subscription: settings_subscription,
            _recalculate_diffs_tasks: Vec::new(),
            _load_diff_task: load_diff_task,
        }
    }

    fn observe_settings(editor: &Entity<SplittableEditor>, cx: &mut Context<Self>) -> Subscription {
        let settings_subscription = cx.observe_global::<SettingsStore>(|_, cx| {
            let commit_view = cx.weak_entity();
            // Run after the current SettingsStore notification wave so every Buffer has
            // refreshed its cached resolved_settings before we resolve and re-diff.
            cx.defer(move |cx| {
                let Some(commit_view) = commit_view.upgrade() else {
                    return;
                };
                commit_view.update(cx, |this, cx| {
                    this.recalculate_diffs_for_current_settings(cx);
                });
            });
        });
        let editor_subscription = cx.observe(editor, |this, _, cx| {
            this.recalculate_diffs_for_current_settings(cx);
        });
        Subscription::join(settings_subscription, editor_subscription)
    }

    /// The whitespace mode and word diff setting `file` should be diffed with,
    /// or `None` for a binary file, which has no diff to recalculate.
    fn settings_for_file(
        file: &CommitLoadedFile,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> Option<(WhitespaceDiffMode, bool)> {
        if file.is_binary {
            return None;
        }
        let buffer = file.buffer.read(cx);
        let language_name = buffer.language().map(|language| language.name());
        let settings = LanguageSettings::resolve(Some(buffer), language_name.as_ref(), cx);
        Some((
            filter.effective_mode(settings.whitespace_diff_mode),
            settings.word_diff_enabled,
        ))
    }

    /// Whether `file` was last shown with other settings than it should be.
    fn needs_recalculation(
        file: &CommitLoadedFile,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> bool {
        Self::settings_for_file(file, filter, cx).is_some_and(|settings| {
            settings != (file.last_whitespace_diff_mode, file.last_word_diff_enabled)
        })
    }

    fn recalculate_diffs_for_current_settings(&mut self, cx: &mut Context<Self>) {
        let files_to_update = self.files_needing_recalculation(0, cx);
        if files_to_update.is_empty() {
            return;
        }
        self._recalculate_diffs_tasks.clear();
        let task = Self::recalculate_files(files_to_update, cx);
        self._recalculate_diffs_tasks.push(task);
    }

    /// Recalculates the files loaded from `first_added` on that need it,
    /// leaving the recalculations already running for earlier files alone.
    fn recalculate_added_files(&mut self, first_added: usize, cx: &mut Context<Self>) {
        let files_to_update = self.files_needing_recalculation(first_added, cx);
        if !files_to_update.is_empty() {
            self._recalculate_diffs_tasks
                .retain(|task| !task.is_ready());
            let task = Self::recalculate_files(files_to_update, cx);
            self._recalculate_diffs_tasks.push(task);
        }
    }

    fn files_needing_recalculation(
        &self,
        first: usize,
        cx: &App,
    ) -> Vec<(usize, CommitLoadedFile)> {
        let filter = self.editor.read(cx).whitespace_diff_filter();
        self.loaded_files
            .iter()
            .enumerate()
            .skip(first)
            .filter(|(_, file)| Self::needs_recalculation(file, filter, cx))
            .map(|(index, file)| (index, file.clone()))
            .collect()
    }

    fn recalculate_files(
        files_to_update: Vec<(usize, CommitLoadedFile)>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |commit_view, cx| {
            let context_lines = cx.update(|cx| multibuffer_context_lines(cx));
            for (index, file) in files_to_update {
                // Settings are read again whenever a recalculation lands, so
                // a change made while it ran still wins, even one back to the
                // settings this pane last showed, which starts no
                // recalculation of its own. One another pane started is
                // waited out, as it may give these settings. One started here
                // is not started again for the same settings, so a diff that
                // cannot hold them ends the loop.
                let mut started_for = None;
                let settings = loop {
                    let Ok(next) = commit_view.update(cx, |commit_view, cx| {
                        let mut recalculation = file.recalculation.borrow_mut();
                        if let Some(task) =
                            recalculation.as_ref().filter(|task| task.peek().is_none())
                        {
                            return ControlFlow::Continue(task.clone());
                        }
                        let filter = commit_view.editor.read(cx).whitespace_diff_filter();
                        let Some(settings) = Self::settings_for_file(&file, filter, cx) else {
                            return ControlFlow::Break(None);
                        };
                        let snapshot = file.diff.read(cx).snapshot(cx);
                        let landed = (
                            snapshot.effective_whitespace_diff_mode(filter),
                            snapshot.word_diff_enabled(),
                        );
                        if landed == settings || started_for == Some(settings) {
                            return ControlFlow::Break(Some(settings));
                        }
                        started_for = Some(settings);
                        let old_text = file.old_text.as_deref().map(Arc::<str>::from);
                        let buffer_snapshot = file.buffer.read(cx).text_snapshot();
                        let task = file
                            .diff
                            .update(cx, |diff, cx| {
                                diff.set_base_text(old_text, buffer_snapshot, cx)
                            })
                            .shared();
                        *recalculation = Some(task.clone());
                        ControlFlow::Continue(task)
                    }) else {
                        return;
                    };
                    match next {
                        ControlFlow::Continue(task) => task.await,
                        ControlFlow::Break(settings) => break settings,
                    }
                };
                let Some((whitespace_diff_mode, word_diff_enabled)) = settings else {
                    continue;
                };
                let Ok(()) = commit_view.update(cx, |commit_view, cx| {
                    let snapshot = file.buffer.read(cx).snapshot();
                    let ranges = Self::excerpt_ranges_for_file(
                        &snapshot,
                        &file.diff,
                        file.is_binary,
                        file.is_deleted,
                        commit_view.editor.read(cx).whitespace_diff_filter(),
                        cx,
                    );
                    commit_view.editor.update(cx, |editor, cx| {
                        editor.update_excerpts_for_path(
                            file.path.clone(),
                            file.buffer.clone(),
                            ranges,
                            context_lines,
                            file.diff.clone(),
                            cx,
                        );
                    });
                    // Loaded files are only ever appended, so the index
                    // still names this file.
                    if let Some(loaded_file) = commit_view
                        .loaded_files
                        .get_mut(index)
                        .filter(|loaded| loaded.diff.entity_id() == file.diff.entity_id())
                    {
                        loaded_file.last_whitespace_diff_mode = whitespace_diff_mode;
                        loaded_file.last_word_diff_enabled = word_diff_enabled;
                    }
                    cx.notify();
                }) else {
                    break;
                };
            }
        })
    }

    fn excerpt_ranges_for_file(
        snapshot: &language::BufferSnapshot,
        buffer_diff: &Entity<BufferDiff>,
        is_binary: bool,
        is_deleted: bool,
        filter: WhitespaceDiffFilter,
        cx: &App,
    ) -> Vec<std::ops::Range<language::Point>> {
        if is_binary || is_deleted {
            vec![language::Point::zero()..snapshot.max_point()]
        } else {
            let diff_snapshot = buffer_diff.read(cx).snapshot(cx);
            if diff_snapshot.is_empty() {
                vec![language::Point::zero()..snapshot.max_point()]
            } else {
                diff_snapshot
                    .hunks_for_whitespace_filter(snapshot, filter)
                    .map(|hunk| hunk.buffer_range.to_point(snapshot))
                    .collect()
            }
        }
    }

    fn file_statuses(&self, cx: &App) -> Option<Arc<HashMap<language::BufferId, FileStatus>>> {
        self.editor
            .read(cx)
            .rhs_editor()
            .read(cx)
            .addon::<CommitDiffAddon>()
            .map(|addon| addon.file_statuses.clone())
    }

    /// Shows files another pane of this commit loaded, filtered by this pane's
    /// own whitespace mode, and the file statuses once that pane has them.
    fn add_loaded_files(
        &mut self,
        files: Vec<CommitLoadedFile>,
        file_statuses: Option<Arc<HashMap<language::BufferId, FileStatus>>>,
        cx: &mut Context<Self>,
    ) {
        let filter = self.editor.read(cx).whitespace_diff_filter();
        let context_lines = multibuffer_context_lines(cx);
        let first_added = self.loaded_files.len();
        for mut file in files {
            self.editor.update(cx, |editor, cx| {
                editor.track_diff_for_whitespace_override(&file.diff, cx);
            });
            let snapshot = file.buffer.read(cx).snapshot();
            let ranges = Self::excerpt_ranges_for_file(
                &snapshot,
                &file.diff,
                file.is_binary,
                file.is_deleted,
                filter,
                cx,
            );
            // The other pane's record says what it showed, but the shared diff
            // may hold a recalculation that pane has not shown yet, or another
            // whitespace mode, and these ranges come from what it holds now.
            let diff_snapshot = file.diff.read(cx).snapshot(cx);
            file.last_whitespace_diff_mode = diff_snapshot.effective_whitespace_diff_mode(filter);
            file.last_word_diff_enabled = diff_snapshot.word_diff_enabled();
            self.editor.update(cx, |editor, cx| {
                editor.update_excerpts_for_path(
                    file.path.clone(),
                    file.buffer.clone(),
                    ranges,
                    context_lines,
                    file.diff.clone(),
                    cx,
                );
            });
            self.loaded_files.push(file);
        }
        if let Some(file_statuses) = file_statuses
            && !self
                .file_statuses(cx)
                .is_some_and(|current| Arc::ptr_eq(&current, &file_statuses))
        {
            let commit_view = cx.weak_entity();
            self.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, _| {
                    editor.register_addon(CommitDiffAddon {
                        file_statuses,
                        commit_view,
                    });
                });
            });
        }
        if self.loaded_files.len() > first_added {
            self.recalculate_added_files(first_added, cx);
            cx.notify();
        }
    }

    async fn append_commit_file(
        commit_view: &WeakEntity<Self>,
        file: CommitFile,
        repository: &Entity<Repository>,
        project: &Entity<Project>,
        commit_sha: &str,
        language_registry: &Arc<LanguageRegistry>,
        fold: bool,
        cx: &mut AsyncWindowContext,
    ) -> Result<(BufferId, FileStatus)> {
        let is_created = file.old_text.is_none();
        let is_deleted = file.new_text.is_none();
        let is_binary = file.is_binary;
        let raw_old_text = file.old_text;
        let raw_new_text = file.new_text.unwrap_or_default();
        let old_text = if is_binary { None } else { raw_old_text };
        let new_text = if is_binary {
            "(binary file not shown)".to_string()
        } else {
            raw_new_text
        };

        let worktree_id = repository
            .read_with(cx, |repository, cx| {
                worktree_id_for_repo_path(repository, project.read(cx), &file.path, cx)
            })
            .context("project has no worktrees")?;

        let short_sha = commit_sha
            .get(0..git::SHORT_SHA_LENGTH)
            .unwrap_or(&commit_sha);
        let file_name = file
            .path
            .file_name()
            .map(|name| name.to_string())
            .unwrap_or_else(|| file.path.display(PathStyle::local()).to_string());
        let display_name = format!("{short_sha} - {file_name}");
        let file = Arc::new(GitBlob {
            path: file.path.clone(),
            is_deleted,
            is_binary,
            worktree_id,
            display_name,
        }) as Arc<dyn language::File>;

        let buffer = build_buffer(new_text, file, language_registry, cx).await?;
        let buffer_id = cx.update(|_window, cx| buffer.read(cx).remote_id())?;

        let status_code = match (is_created, is_deleted) {
            (true, _) => StatusCode::Added,
            (_, true) => StatusCode::Deleted,
            (_, _) => StatusCode::Modified,
        };
        let file_status = FileStatus::Tracked(TrackedStatus {
            index_status: status_code,
            worktree_status: StatusCode::Unmodified,
        });

        let old_text_for_reload = old_text.clone();
        let buffer_diff = if is_binary {
            cx.update(|_window, cx| {
                let snapshot = buffer.read(cx).snapshot();

                cx.new(|cx| {
                    BufferDiff::new_unchanged(
                        &snapshot,
                        snapshot.language().cloned(),
                        Some(language_registry.clone()),
                        cx,
                    )
                })
            })?
        } else {
            build_buffer_diff(old_text, &buffer, language_registry, cx).await?
        };

        let filter = commit_view.read_with(cx, |commit_view, cx| {
            commit_view.editor.read(cx).whitespace_diff_filter()
        })?;
        let (excerpt_ranges, path, last_whitespace_diff_mode, last_word_diff_enabled) =
            cx.update(|_window, cx| {
                let buffer_ref = buffer.read(cx);
                let snapshot = buffer_ref.snapshot();
                let diff_snapshot = buffer_diff.read(cx).snapshot(cx);
                let path = PathKey::with_sort_prefix(
                    FILE_NAMESPACE_SORT_PREFIX,
                    snapshot.file().unwrap().path().clone(),
                );

                let ranges = Self::excerpt_ranges_for_file(
                    &snapshot,
                    &buffer_diff,
                    is_binary,
                    is_deleted,
                    filter,
                    cx,
                );

                // Records the mode the ranges were built from. The diff
                // computes a mode the view chose before it existed only once
                // it is tracked after the batches below, so until then the
                // ranges show every change, and the recalculation there
                // rebuilds them.
                (
                    ranges,
                    path,
                    diff_snapshot.effective_whitespace_diff_mode(filter),
                    diff_snapshot.word_diff_enabled(),
                )
            })?;

        // Batch the insertion of excerpts and yield between batches, to avoid
        // blocking the main thread when a single file has many hunks.
        const EXCERPT_BATCH_SIZE: usize = 10;
        let total = excerpt_ranges.len();
        let mut batch_end = 0;
        while batch_end < total {
            let is_first_batch = batch_end == 0;
            batch_end = (batch_end + EXCERPT_BATCH_SIZE).min(total);
            let ranges = excerpt_ranges[..batch_end].to_vec();
            commit_view.update_in(cx, |commit_view, window, cx| {
                commit_view.editor.update(cx, |editor, cx| {
                    editor.update_excerpts_for_path(
                        path.clone(),
                        buffer.clone(),
                        ranges,
                        multibuffer_context_lines(cx),
                        buffer_diff.clone(),
                        cx,
                    );

                    if is_first_batch && editor.diff_view_style() == DiffViewStyle::Split {
                        editor.split(window, cx);
                    }

                    if is_first_batch && fold {
                        editor.rhs_editor().update(cx, |editor, cx| {
                            editor.fold_buffer(buffer_id, cx);
                        });
                    }
                });
            })?;
            if batch_end < total {
                yield_now().await;
            }
        }

        // Registered only once every batch is in, so a recalculation that
        // rebuilds the file's excerpts never has an older batch land after it.
        commit_view.update_in(cx, |commit_view, _, cx| {
            let loaded_file = CommitLoadedFile {
                path: path.clone(),
                buffer: buffer.clone(),
                diff: buffer_diff.clone(),
                old_text: old_text_for_reload,
                is_binary,
                is_deleted,
                last_whitespace_diff_mode,
                last_word_diff_enabled,
                recalculation: Rc::default(),
            };
            commit_view.editor.update(cx, |editor, cx| {
                editor.track_diff_for_whitespace_override(&buffer_diff, cx);
            });
            let index = commit_view.loaded_files.len();
            commit_view.loaded_files.push(loaded_file);
            commit_view.recalculate_added_files(index, cx);
            cx.notify();
        })?;

        Ok((buffer_id, file_status))
    }

    /// Positions the file's header at the top of the viewport and places the cursor
    /// at the start of its first excerpt, without adding a navigation history entry.
    ///
    /// The buffer must be the first file inserted into the view, with its header
    /// within the initial header-height display rows. Call this before appending
    /// other files so the scroll anchor preserves its position as they are inserted.
    fn reveal_first_file(
        &mut self,
        buffer_id: BufferId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.rhs_editor().update(cx, |editor, cx| {
                let display_snapshot = editor.display_snapshot(cx);
                let header_height = display_snapshot.buffer_header_height();

                // Since we're guaranteed that the file we're
                // dealing with is the first one for which excerpts
                // are added, we can constrain our search range to
                // simply
                // `DisplayRow(0)..DisplayRow(header_height)`, as
                // the block should always be found within that.
                let header = display_snapshot
                    .blocks_in_range(DisplayRow(0)..DisplayRow(header_height))
                    .find_map(|(row, block)| match block {
                        Block::BufferHeader { excerpt, .. } if excerpt.buffer_id() == buffer_id => {
                            Some((row, excerpt.start_anchor))
                        }
                        Block::FoldedBuffer { first_excerpt, .. }
                            if first_excerpt.buffer_id() == buffer_id =>
                        {
                            Some((row, first_excerpt.start_anchor))
                        }
                        _ => None,
                    });

                if let Some((header_row, anchor)) = header {
                    editor.change_selections(
                        SelectionEffects::no_scroll().nav_history(false),
                        window,
                        cx,
                        |selections| selections.select_ranges([anchor..anchor]),
                    );

                    // The excerpt's anchor points to its first text line, below the file header.
                    // Scrolling to that anchor alone would leave the header above the viewport.
                    //
                    // As such, we use the difference between the header and text display rows as an
                    // offset so the viewport starts at the header while following the text anchor
                    // as other files might be inserted before it.
                    let anchor_row = anchor.to_display_point(&display_snapshot).row().as_f64();
                    let offset = gpui::point(0.0, header_row.as_f64() - anchor_row);

                    editor.set_scroll_anchor(ScrollAnchor { offset, anchor }, window, cx);
                }
            });
        });
    }

    fn has_hidden_whitespace_changes(&self, cx: &App) -> bool {
        let filter = self.editor.read(cx).whitespace_diff_filter();
        self.multibuffer.read(cx).is_empty()
            && self.loaded_files.iter().any(|file| {
                let snapshot = file.diff.read(cx).snapshot(cx);
                !snapshot.is_empty() && snapshot.is_empty_for_whitespace_filter(filter)
            })
    }

    fn render_hidden_whitespace_notice(&self, cx: &App) -> impl IntoElement {
        // The editor is not drawn while it has nothing to show, so the view's
        // focus handle and its whitespace actions live here instead.
        let focus_handle = self.editor.focus_handle(cx);
        SplittableEditor::handle_whitespace_diff_mode_actions(v_flex(), &self.editor)
            .track_focus(&focus_handle)
            .key_context("EmptyPane")
            .on_action(|_: &menu::SelectNext, window, cx| window.focus_next(cx))
            .on_action(|_: &menu::SelectPrevious, window, cx| window.focus_prev(cx))
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap_1()
            .child(Label::new(
                "No visible changes (whitespace changes are hidden)",
            ))
            .child(
                Button::new("show-all-changes", "Show All Changes")
                    .tab_index(0isize)
                    .on_click({
                        let editor = self.editor.clone();
                        move |_, _, cx| {
                            editor.update(cx, |editor, cx| {
                                editor.set_whitespace_diff_mode(WhitespaceDiffMode::None, cx);
                            });
                        }
                    }),
            )
    }

    fn render_shallow_boundary_notice(&self, cx: &App) -> impl IntoElement {
        let commit_sha = self.commit.sha.to_string();
        let repository = self.repository.clone();
        let workspace = self.workspace.clone();
        let stash = self.stash;
        let file_filter = self.file_filter.clone();
        let reveal_file = self.reveal_file.clone();
        let unshallow_state = self.repository.read(cx).unshallow_state();
        let can_fetch = !self.project.read(cx).is_via_collab()
            && unshallow_state != UnshallowState::Unshallowed;
        let fetch_in_flight = unshallow_state == UnshallowState::InProgress;
        v_flex()
            .flex_grow(1.)
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                Label::new("This commit is at the boundary of a shallow clone.")
                    .color(Color::Muted),
            )
            .child(
                Label::new(
                    "Its parent history was not fetched, so the changes it introduced cannot be shown.",
                )
                .color(Color::Muted),
            )
            .child(
                h_flex()
                    .gap_2()
                    .when(can_fetch, |this| {
                        let commit_sha = commit_sha.clone();
                        let repository = repository.clone();
                        let workspace = workspace.clone();
                        let file_filter = file_filter.clone();
                        let reveal_file = reveal_file.clone();
                        this.child(
                            Button::new(
                                "fetch-unshallow",
                                if fetch_in_flight {
                                    "Fetching…"
                                } else {
                                    "Fetch Missing History"
                                },
                            )
                                .style(ButtonStyle::Filled)
                                .disabled(fetch_in_flight)
                                .tooltip(Tooltip::text(
                                    "Run `git fetch --unshallow` to download the full history, then show this commit's changes.",
                                ))
                                .on_click(move |_, window, cx| {
                                    let fetch = crate::commit_tooltip::fetch_unshallow(
                                        repository.clone(),
                                        workspace.clone(),
                                        window,
                                        cx,
                                    );
                                    let commit_sha = commit_sha.clone();
                                    let repository = repository.downgrade();
                                    let workspace = workspace.clone();
                                    let file_filter = file_filter.clone();
                                    let reveal_file = reveal_file.clone();
                                    window
                                        .spawn(cx, async move |cx| {
                                            fetch.await?;
                                            cx.update(|window, cx| {
                                                Self::open_with_options(
                                                    commit_sha,
                                                    repository,
                                                    workspace,
                                                    CommitViewOptions {
                                                        stash,
                                                        file_filter,
                                                        reveal_file,
                                                    },
                                                    false,
                                                    window,
                                                    cx,
                                                )
                                            })
                                        })
                                        .detach_and_log_err(cx);
                                }),
                        )
                    })
                    .child(
                        Button::new(
                            "load-shallow-snapshot",
                            if file_filter.is_some() {
                                "Load File Snapshot"
                            } else {
                                "Load Full Snapshot"
                            },
                        )
                            .style(ButtonStyle::Outlined)
                            .tooltip(Tooltip::text(if file_filter.is_some() {
                                "Show this file's full contents at this commit as added."
                            } else {
                                "Show every file at this commit as added. This can be slow in large repositories."
                            }))
                            .on_click(move |_, window, cx| {
                                Self::open_with_options(
                                    commit_sha.clone(),
                                    repository.downgrade(),
                                    workspace.clone(),
                                    CommitViewOptions {
                                        stash,
                                        file_filter: file_filter.clone(),
                                        reveal_file: reveal_file.clone(),
                                    },
                                    true,
                                    window,
                                    cx,
                                );
                            }),
                    ),
            )
    }

    fn render_commit_avatar(
        &self,
        sha: &SharedString,
        size: impl Into<gpui::AbsoluteLength>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        CommitAvatar::new(
            sha,
            Some(self.commit.author_email.clone()),
            self.remote.as_ref(),
        )
        .size(size)
        .render(window, cx)
    }

    fn calculate_changed_lines(&self, cx: &App) -> (u32, u32) {
        self.multibuffer.read(cx).snapshot(cx).total_changed_lines()
    }

    fn open_file_at_head(
        &mut self,
        file: &Arc<dyn language::File>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rel_path = file.path().clone();
        let worktree_id = file.worktree_id(cx);
        let repo_path = RepoPath::from_rel_path(&rel_path);
        let project_path = self
            .repository
            .read(cx)
            .repo_path_to_project_path(&repo_path, cx)
            .unwrap_or(project::ProjectPath {
                worktree_id,
                path: rel_path,
            });

        self.workspace
            .update(cx, |workspace, cx| {
                workspace
                    .open_path_preview(project_path, None, false, false, true, window, cx)
                    .detach_and_log_err(cx);
            })
            .log_err();
    }

    fn open_file_at_head_action(
        &mut self,
        _: &OpenFileAtHead,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(file) = self
            .editor
            .read(cx)
            .focused_editor()
            .read(cx)
            .active_buffer(cx)
            .and_then(|buffer| buffer.read(cx).file().cloned())
        else {
            return;
        };
        self.open_file_at_head(&file, window, cx);
    }

    fn render_header(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let commit = &self.commit;
        let author_name = commit.author_name.clone();
        let author_email = commit.author_email.clone();
        let commit_sha = commit.sha.clone();
        let commit_date = time::OffsetDateTime::from_unix_timestamp(commit.commit_timestamp)
            .unwrap_or_else(|_| time::OffsetDateTime::now_utc());
        let date_string = crate::git_timestamp::format_git_timestamp(
            commit_date,
            time_format::TimestampFormat::MediumAbsolute,
            cx,
        );

        let avatar_size = rems_from_px(40_f32);
        let avatar_size_px = avatar_size.to_pixels(window.rem_size());
        let gutter_width = self.editor.update(cx, |editor, cx| {
            let editor = editor.rhs_editor().clone();
            editor.update(cx, |editor, cx| {
                let snapshot = editor.snapshot(window, cx);
                let style = editor.style(cx);
                let font_id = window.text_system().resolve_font(&style.text.font());
                let font_size = style.text.font_size.to_pixels(window.rem_size());
                snapshot
                    .gutter_dimensions(font_id, font_size, style, window, cx)
                    .full_width()
            })
        });
        let avatar_min_side_padding = rems_from_px(6_f32).to_pixels(window.rem_size());
        let avatar_container_min = avatar_size_px + avatar_min_side_padding;
        let avatar_container_width = gutter_width.max(avatar_container_min);

        let clipboard_has_sha = cx
            .read_from_clipboard()
            .and_then(|entry| entry.text())
            .map_or(false, |clipboard_text| {
                clipboard_text.trim() == commit_sha.as_ref()
            });

        let (copy_icon, copy_icon_color) = if clipboard_has_sha {
            (IconName::Check, Color::Success)
        } else {
            (IconName::Copy, Color::Muted)
        };

        let has_more = self.commit.message.trim().contains('\n');
        let is_expanded = self.message_expanded;
        let expand_tooltip = if is_expanded {
            "Fold Commit Description"
        } else {
            "Expand Commit Description"
        };

        v_flex()
            .w_full()
            .py_2p5()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .child(
                h_flex()
                    .pr_2p5()
                    .w_full()
                    .flex_wrap()
                    .justify_between()
                    .child(
                        h_flex()
                            .child(
                                h_flex()
                                    .flex_none()
                                    .w(avatar_container_width)
                                    .justify_center()
                                    .child(self.render_commit_avatar(
                                        &commit.sha,
                                        avatar_size,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(
                                v_flex()
                                    .child(h_flex().gap_1().child(Label::new(author_name)).when(
                                        has_more,
                                        |this| {
                                            this.child(
                                                Disclosure::new(
                                                    "commit-message-disclosure",
                                                    is_expanded,
                                                )
                                                .closed_icon(IconName::ExpandVertical)
                                                .opened_icon(IconName::FoldVertical)
                                                .tooltip(Tooltip::text(expand_tooltip))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.message_expanded = !this.message_expanded;
                                                    cx.notify();
                                                })),
                                            )
                                        },
                                    ))
                                    .child(
                                        h_flex()
                                            .gap_1p5()
                                            .child(
                                                Label::new(date_string)
                                                    .color(Color::Muted)
                                                    .size(LabelSize::Small),
                                            )
                                            .child(
                                                Label::new("•")
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted)
                                                    .alpha(0.5),
                                            )
                                            .child(
                                                Label::new(author_email)
                                                    .color(Color::Muted)
                                                    .size(LabelSize::Small),
                                            ),
                                    ),
                            ),
                    )
                    .when(self.stash.is_none(), |this| {
                        this.child(
                            Button::new("sha", "Commit SHA")
                                .start_icon(
                                    Icon::new(copy_icon)
                                        .size(IconSize::Small)
                                        .color(copy_icon_color),
                                )
                                .tooltip({
                                    let commit_sha = commit_sha.clone();
                                    move |_, cx| {
                                        Tooltip::with_meta(
                                            "Copy Commit SHA",
                                            None,
                                            commit_sha.clone(),
                                            cx,
                                        )
                                    }
                                })
                                .on_click(move |_, _, cx| {
                                    cx.stop_propagation();
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        commit_sha.to_string(),
                                    ));
                                }),
                        )
                    }),
            )
            .children(self.render_commit_message(avatar_container_width, window, cx))
    }

    fn render_commit_message(
        &self,
        avatar_spacer: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let message = self.commit.message.trim();
        if message.is_empty() {
            return None;
        }

        let markdown_style = MarkdownStyle {
            soft_break_as_hard_break: true,
            ..hover_markdown_style(window, cx)
        };

        let is_expanded = self.message_expanded;

        let has_more = message.contains('\n');
        let collapsed = has_more && !is_expanded;
        let collapsed_height = window.line_height();
        let max_expanded_height = window.line_height() * 12.;

        Some(
            h_flex()
                .w_full()
                .pr_2p5()
                .child(h_flex().flex_none().w(avatar_spacer))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .id("commit-message")
                                .size_full()
                                .text_sm()
                                .when(collapsed, |this| this.h(collapsed_height).overflow_hidden())
                                .when(!collapsed, |this| {
                                    this.max_h(max_expanded_height)
                                        .overflow_y_scroll()
                                        .track_scroll(&self.message_scroll_handle)
                                })
                                .child(MarkdownElement::new(self.message.clone(), markdown_style)),
                        )
                        .vertical_scrollbar_for(&self.message_scroll_handle, window, cx),
                ),
        )
    }

    fn apply_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Apply",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, not applying"));
                    }
                    Ok(repo.stash_apply(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn pop_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Pop",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, pop aborted"));
                    }
                    Ok(repo.stash_pop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await?,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn remove_stash(workspace: &mut Workspace, window: &mut Window, cx: &mut App) {
        Self::stash_action(
            workspace,
            "Drop",
            window,
            cx,
            async move |repository, sha, stash, commit_view, workspace, cx| {
                let result = repository.update(cx, |repo, cx| {
                    if !stash_matches_index(&sha, stash, repo) {
                        return Err(anyhow::anyhow!("Stash has changed, drop aborted"));
                    }
                    Ok(repo.stash_drop(Some(stash), cx))
                });

                match result {
                    Ok(task) => task.await??,
                    Err(err) => {
                        Self::close_commit_view(commit_view, workspace, cx).await?;
                        return Err(err);
                    }
                };
                Self::close_commit_view(commit_view, workspace, cx).await?;
                anyhow::Ok(())
            },
        );
    }

    fn stash_action<AsyncFn>(
        workspace: &mut Workspace,
        str_action: &str,
        window: &mut Window,
        cx: &mut App,
        callback: AsyncFn,
    ) where
        AsyncFn: AsyncFnOnce(
                Entity<Repository>,
                &SharedString,
                usize,
                Entity<CommitView>,
                WeakEntity<Workspace>,
                &mut AsyncWindowContext,
            ) -> anyhow::Result<()>
            + 'static,
    {
        let Some(commit_view) = workspace.active_item_as::<CommitView>(cx) else {
            return;
        };
        let Some(stash) = commit_view.read(cx).stash else {
            return;
        };
        let sha = commit_view.read(cx).commit.sha.clone();
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("{} stash@{{{}}}?", str_action, stash),
            None,
            &[str_action, "Cancel"],
            cx,
        );

        let workspace_weak = workspace.weak_handle();
        let commit_view_entity = commit_view;

        window
            .spawn(cx, async move |cx| {
                if answer.await != Ok(0) {
                    return anyhow::Ok(());
                }

                let Some(workspace) = workspace_weak.upgrade() else {
                    return Ok(());
                };

                let repo = workspace.update(cx, |workspace, cx| {
                    workspace
                        .panel::<GitPanel>(cx)
                        .and_then(|p| p.read(cx).active_repository.clone())
                });

                let Some(repo) = repo else {
                    return Ok(());
                };

                callback(repo, &sha, stash, commit_view_entity, workspace_weak, cx).await?;
                anyhow::Ok(())
            })
            .detach_and_notify_err(workspace.weak_handle(), window, cx);
    }

    async fn close_commit_view(
        commit_view: Entity<CommitView>,
        workspace: WeakEntity<Workspace>,
        cx: &mut AsyncWindowContext,
    ) -> anyhow::Result<()> {
        workspace
            .update_in(cx, |workspace, window, cx| {
                let active_pane = workspace.active_pane();
                let commit_view_id = commit_view.entity_id();
                active_pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(commit_view_id, SaveIntent::Skip, window, cx)
                })
            })?
            .await?;
        anyhow::Ok(())
    }
}

impl language::File for GitBlob {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> DiskState {
        DiskState::Historic {
            was_deleted: self.is_deleted,
        }
    }

    fn path_style(&self, _: &App) -> PathStyle {
        PathStyle::local()
    }

    fn path(&self) -> &Arc<RelPath> {
        self.path.as_ref()
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.path.as_std_path().to_path_buf()
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        self.display_name.as_ref()
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _cx: &App) -> language::proto::File {
        unimplemented!()
    }

    fn is_private(&self) -> bool {
        false
    }

    fn can_open(&self) -> bool {
        !self.is_binary
    }
}

pub(crate) async fn build_buffer(
    mut text: String,
    blob: Arc<dyn File>,
    language_registry: &Arc<language::LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<Buffer>> {
    let line_ending = LineEnding::detect(&text);
    LineEnding::normalize(&mut text);
    let text = Rope::from(text);
    let language =
        cx.update(|_, cx| language_registry.language_for_file(&blob, Some(&text), cx))?;
    let language = if let Some(language_id) = language {
        language_registry
            .load_language(language_id)
            .await
            .ok()
            .and_then(|e| e.log_err())
    } else {
        None
    };
    let buffer = cx.new(|cx| {
        let buffer = TextBuffer::new_normalized(
            ReplicaId::LOCAL,
            cx.entity_id().as_non_zero_u64().into(),
            line_ending,
            text,
        );
        let mut buffer = Buffer::build(buffer, Some(blob), Capability::ReadWrite, cx);
        buffer.set_language_registry(language_registry.clone());
        buffer.set_language_async(language, cx);
        buffer
    });
    Ok(buffer)
}

async fn build_buffer_diff(
    mut old_text: Option<String>,
    buffer: &Entity<Buffer>,
    language_registry: &Arc<LanguageRegistry>,
    cx: &mut AsyncWindowContext,
) -> Result<Entity<BufferDiff>> {
    if let Some(old_text) = &mut old_text {
        LineEnding::normalize(old_text);
    }

    let language = cx.update(|_, cx| buffer.read(cx).language().cloned())?;
    let buffer = cx.update(|_, cx| buffer.read(cx).snapshot())?;

    let diff = cx.new(|cx| {
        let mut diff = BufferDiff::new(&buffer.text, language, Some(language_registry.clone()), cx);
        diff.set_file(buffer.file().cloned());
        diff
    });

    diff.update(cx, |diff, cx| {
        diff.set_base_text(
            old_text.map(|old_text| Arc::from(old_text.as_str())),
            buffer.text.clone(),
            cx,
        )
    })
    .await;

    Ok(diff)
}

impl EventEmitter<EditorEvent> for CommitView {}

impl Focusable for CommitView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Item for CommitView {
    type Event = EditorEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitCommit).color(Color::Muted))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        let short_sha = self.commit.sha.get(0..7).unwrap_or(&*self.commit.sha);
        let subject = truncate_and_trailoff(self.commit.message.split('\n').next().unwrap(), 20);
        format!("{short_sha} — {subject}").into()
    }

    fn tab_tooltip_content(&self, _: &App) -> Option<TabTooltipContent> {
        let short_sha = self.commit.sha.get(0..16).unwrap_or(&*self.commit.sha);
        let subject = self.commit.message.split('\n').next().unwrap();

        Some(TabTooltipContent::Custom(Box::new(Tooltip::element({
            let subject = subject.to_string();
            let short_sha = short_sha.to_string();

            move |_, _| {
                v_flex()
                    .child(Label::new(subject.clone()))
                    .child(
                        Label::new(short_sha.clone())
                            .color(Color::Muted)
                            .size(LabelSize::Small),
                    )
                    .into_any_element()
            }
        }))))
    }

    fn to_item_events(event: &EditorEvent, f: &mut dyn FnMut(ItemEvent)) {
        Editor::to_item_events(event, f)
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("Commit View Opened")
    }

    fn deactivated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.deactivated(window, cx));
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
            Some(self.editor.clone().into())
        } else if type_id == TypeId::of::<Editor>() {
            Some(self.editor.read(cx).rhs_editor().clone().into())
        } else {
            None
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
        self.editor.read(cx).for_each_project_item(cx, f)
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
            });
        });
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

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor.update(cx, |editor, cx| {
            editor.added_to_workspace(workspace, window, cx)
        });
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let Some(workspace_entity) = self.workspace.upgrade() else {
            return Task::ready(None);
        };
        let source = cx.entity();
        let project = self.project.clone();
        let diff_view_style = self.editor.read(cx).diff_view_style();
        // Each pane gets its own multibuffer, sharing the buffers and diffs:
        // the whitespace mode a pane shows is set on its multibuffer and
        // decides which excerpts it has, so sharing one would apply a mode
        // chosen in one pane to both.
        let multibuffer = cx.new(|cx| {
            let mut multibuffer = MultiBuffer::new(Capability::ReadOnly);
            multibuffer.set_all_diff_hunks_expanded(cx);
            multibuffer
        });
        let loaded_files = self.loaded_files.clone();
        let file_statuses = self.file_statuses(cx);
        let clone = cx.new(|cx| {
            let editor = cx.new({
                let project = project.clone();
                let workspace_entity = workspace_entity.clone();
                let multibuffer = multibuffer.clone();
                move |cx| {
                    let editor = SplittableEditor::new(
                        diff_view_style,
                        multibuffer,
                        project,
                        workspace_entity,
                        window,
                        cx,
                    );
                    editor.set_diff_hunk_renderer(Some(Arc::new(HiddenDiffHunkRenderer)), cx);
                    editor.rhs_editor().update(cx, |editor, cx| {
                        editor.set_show_bookmarks(false, cx);
                        editor.set_show_breakpoints(false, cx);
                        editor.set_show_diff_review_button(true, cx);
                    });
                    editor
                }
            });
            let settings_subscription = Self::observe_settings(&editor, cx);
            // Files the source pane loads after the split reach this pane too.
            let source_subscription = cx.observe(&source, |this: &mut Self, source, cx| {
                let source = source.read(cx);
                let new_files = source
                    .loaded_files
                    .get(this.loaded_files.len()..)
                    .unwrap_or_default()
                    .to_vec();
                let file_statuses = source.file_statuses(cx);
                this.add_loaded_files(new_files, file_statuses, cx);
            });
            let language_registry = project.read(cx).languages().clone();
            let message = cx.new(|cx| {
                Markdown::new(
                    self.commit.message.clone(),
                    Some(language_registry),
                    None,
                    cx,
                )
            });
            Self {
                editor,
                message,
                message_expanded: self.message_expanded,
                message_scroll_handle: ScrollHandle::new(),
                multibuffer,
                commit: self.commit.clone(),
                stash: self.stash,
                repository: self.repository.clone(),
                project: self.project.clone(),
                workspace: self.workspace.clone(),
                remote: self.remote.clone(),
                is_shallow_boundary: self.is_shallow_boundary,
                file_filter: self.file_filter.clone(),
                reveal_file: self.reveal_file.clone(),
                loaded_files: Vec::new(),
                _settings_subscription: Subscription::join(
                    settings_subscription,
                    source_subscription,
                ),
                _recalculate_diffs_tasks: Vec::new(),
                _load_diff_task: Task::ready(Ok(())),
            }
        });
        clone.update(cx, |clone, cx| {
            clone.add_loaded_files(loaded_files, file_statuses, cx);
        });
        Task::ready(Some(clone))
    }
}

impl Render for CommitView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_stash = self.stash.is_some();
        let is_editor_empty = self.editor.read(cx).rhs_editor().read(cx).is_empty(cx);

        v_flex()
            .key_context(if is_stash { "StashDiff" } else { "CommitDiff" })
            .on_action(cx.listener(Self::open_file_at_head_action))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .child(self.render_header(window, cx))
            .when(!is_editor_empty, |this| {
                this.child(div().flex_grow(1.).child(self.editor.clone()))
            })
            .when(
                is_editor_empty && self.has_hidden_whitespace_changes(cx),
                |this| this.child(self.render_hidden_whitespace_notice(cx)),
            )
            .when(self.is_shallow_boundary, |this| {
                this.child(self.render_shallow_boundary_notice(cx))
            })
    }
}

pub struct CommitViewToolbar {
    commit_view: Option<WeakEntity<CommitView>>,
    _commit_view_subscription: Option<Subscription>,
}

impl CommitViewToolbar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        cx.observe_global::<SettingsStore>(|_, cx| cx.notify())
            .detach();
        Self {
            commit_view: None,
            _commit_view_subscription: None,
        }
    }
}

impl EventEmitter<ToolbarItemEvent> for CommitViewToolbar {}

impl Render for CommitViewToolbar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(commit_view) = self.commit_view.as_ref().and_then(|w| w.upgrade()) else {
            return div();
        };

        let commit_view_ref = commit_view.read(cx);
        let is_stash = commit_view_ref.stash.is_some();

        let (additions, deletions) = commit_view_ref.calculate_changed_lines(cx);

        let commit_sha = commit_view_ref.commit.sha.clone();

        let remote_info = commit_view_ref.remote.as_ref().map(|remote| {
            let provider = remote.host.name();
            let parsed_remote = ParsedGitRemote {
                owner: remote.owner.as_ref().into(),
                repo: remote.repo.as_ref().into(),
            };
            let params = BuildCommitPermalinkParams { sha: &commit_sha };
            let url = remote
                .host
                .build_commit_permalink(&parsed_remote, params)
                .to_string();
            (provider, url)
        });

        let sha_for_graph = commit_sha.to_string();

        h_flex()
            .gap_1()
            .when(additions > 0 || deletions > 0, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .child(DiffStat::new(
                            "toolbar-diff-stat",
                            additions as usize,
                            deletions as usize,
                        ))
                        .child(Divider::vertical()),
                )
            })
            .child(
                IconButton::new("buffer-search", IconName::MagnifyingGlass)
                    .icon_size(IconSize::Small)
                    .tooltip(move |_, cx| {
                        Tooltip::for_action(
                            "Buffer Search",
                            &zed_actions::buffer_search::Deploy::find(),
                            cx,
                        )
                    })
                    .on_click(|_, window, cx| {
                        window.dispatch_action(
                            Box::new(zed_actions::buffer_search::Deploy::find()),
                            cx,
                        );
                    }),
            )
            .when(!is_stash, |this| {
                this.child(
                    IconButton::new("show-in-git-graph", IconName::GitGraph)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text("Show in Git Graph"))
                        .on_click(move |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::git_graph::OpenAtCommit {
                                    sha: sha_for_graph.clone(),
                                }),
                                cx,
                            );
                        }),
                )
                .children(remote_info.map(|(provider_name, url)| {
                    let icon = ui::git_hosting_provider_icon(provider_name.as_str());

                    IconButton::new("view_on_provider", icon)
                        .icon_size(IconSize::Small)
                        .tooltip(Tooltip::text(format!("View on {}", provider_name)))
                        .on_click(move |_, _, cx| cx.open_url(&url))
                }))
            })
    }
}

impl ToolbarItemView for CommitViewToolbar {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        if let Some(entity) = active_pane_item.and_then(|i| i.act_as::<CommitView>(cx)) {
            self._commit_view_subscription = Some(cx.observe(&entity, |_, _, cx| cx.notify()));
            self.commit_view = Some(entity.downgrade());
            return ToolbarItemLocation::PrimaryRight;
        }
        self._commit_view_subscription = None;
        self.commit_view = None;
        ToolbarItemLocation::Hidden
    }

    fn pane_focus_update(
        &mut self,
        _pane_focused: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }
}

fn stash_matches_index(sha: &str, stash_index: usize, repo: &Repository) -> bool {
    repo.stash_entries
        .entries
        .get(stash_index)
        .map(|entry| entry.oid.to_string() == sha)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{EmptyView, TestAppContext, UpdateGlobal, VisualTestContext};
    use indoc::indoc;
    use language::{Language, LanguageConfig, LanguageMatcher, markdown_lang};
    use project::FakeFs;
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::Path;
    use util::path;
    use workspace::MultiWorkspace;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            language_model::init(cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    /// Opens a commit view for a commit that modifies `a.txt` and `b.txt`.
    async fn open_test_commit_view(
        file_filter: Option<RepoPath>,
        cx: &mut TestAppContext,
    ) -> (Entity<CommitView>, &mut VisualTestContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({ ".git": {}, "a.txt": "a new\n", "b.txt": "b new\n" }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Subject\n\nA longer description.".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: ["a.txt", "b.txt"]
                .map(|path| CommitFile {
                    path: RepoPath::new(path).expect("valid repository path"),
                    old_text: Some(format!("{path} old\n")),
                    new_text: Some(format!("{path} new\n")),
                    is_binary: false,
                })
                .into(),
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions {
                        file_filter,
                        ..Default::default()
                    },
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();
        (commit_view, cx)
    }

    fn folded_files(commit_view: &CommitView, cx: &App) -> usize {
        let editor = commit_view.editor.read(cx).rhs_editor().read(cx);
        commit_view
            .multibuffer
            .read(cx)
            .all_buffers()
            .iter()
            .filter(|buffer| editor.is_buffer_folded(buffer.read(cx).remote_id(), cx))
            .count()
    }

    #[gpui::test]
    async fn test_commit_view_opens_with_defaults(cx: &mut TestAppContext) {
        init_test(cx);
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(!commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 0);
        });
    }

    #[gpui::test]
    async fn test_commit_view_settings_expand_description_and_collapse_files(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    let commit_view = settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default();
                    commit_view.expand_description = Some(true);
                    commit_view.expand_files = Some(false);
                })
            });
        });
        let (commit_view, cx) = open_test_commit_view(None, cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert!(commit_view.message_expanded);
            assert_eq!(folded_files(commit_view, cx), 2);
        });
    }

    #[gpui::test]
    async fn test_commit_view_filtered_to_file_ignores_collapse_files(cx: &mut TestAppContext) {
        init_test(cx);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .git
                        .get_or_insert_default()
                        .commit_view
                        .get_or_insert_default()
                        .expand_files = Some(false);
                })
            });
        });
        let file_filter = RepoPath::new("a.txt").expect("valid repository path");
        let (commit_view, cx) = open_test_commit_view(Some(file_filter), cx).await;

        commit_view.read_with(cx, |commit_view, cx| {
            assert_eq!(folded_files(commit_view, cx), 0);
        });
    }

    #[gpui::test]
    async fn test_build_buffer_resolves_injected_languages(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let store = SettingsStore::test(cx);
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.add(markdown_lang());
        language_registry.add(Arc::new(markdown_inline_lang()));

        let window = cx.add_window(|_, _| EmptyView);
        let mut async_cx = window
            .update(cx, |_, window, cx| window.to_async(cx))
            .expect("window should be open");

        let text = indoc! {"
            # Title

            Some *emphasized* text.
        "}
        .to_string();
        let blob = Arc::new(GitBlob {
            path: RepoPath::new("notes.md").unwrap(),
            worktree_id: WorktreeId::from_usize(0),
            is_deleted: false,
            is_binary: false,
            display_name: "abc1234 - notes.md".into(),
        }) as Arc<dyn File>;

        let buffer = build_buffer(text, blob, &language_registry, &mut async_cx)
            .await
            .expect("buffer should build");

        cx.run_until_parked();

        buffer.read_with(cx, |buffer, _| {
            let language = buffer.language().expect("buffer should have a language");
            assert_eq!(language.name().as_ref(), "Markdown");

            let layers = buffer
                .snapshot()
                .syntax_layers()
                .map(|layer| layer.language.name().to_string())
                .collect::<Vec<_>>();
            assert!(
                layers.iter().any(|name| name == "Markdown-Inline"),
                "emphasis, links, and fenced code blocks are highlighted by the injected \
                 Markdown-Inline grammar, but the buffer parsed with layers {layers:?}",
            );
        });
    }

    #[gpui::test]
    fn test_git_blob_language_detection_ignores_display_name(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store
                .set_user_settings(r#"{"file_types":{"JSONC":["tsconfig*.json"]}}"#, cx)
                .expect("valid file type settings");
            cx.set_global(store);
        });

        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.register_test_language(LanguageConfig {
            name: "JSON".into(),
            matcher: Arc::new(LanguageMatcher {
                path_suffixes: vec!["json".into(), "flake.lock".into()],
                ..LanguageMatcher::default()
            }),
            ..LanguageConfig::default()
        });
        language_registry.register_test_language(LanguageConfig {
            name: "JSONC".into(),
            ..LanguageConfig::default()
        });

        let languages = cx.update(|cx| {
            [
                ("flake.lock", "abc1234 - flake.lock"),
                ("flake.lock", "flake.lock @ abc1234"),
                ("nix/flake.lock", "abc1234 - flake.lock"),
                ("nix/flake.lock", "flake.lock @ abc1234"),
                ("web/tsconfig.json", "abc1234 - tsconfig.json"),
                ("web/tsconfig.json", "tsconfig.json @ abc1234"),
            ]
            .map(|(path, display_name)| {
                let blob = Arc::new(GitBlob {
                    path: RepoPath::new(path).expect("valid repository path"),
                    worktree_id: WorktreeId::from_usize(0),
                    is_deleted: false,
                    is_binary: false,
                    display_name: display_name.to_string(),
                }) as Arc<dyn File>;
                assert_eq!(blob.file_system_abs_path(cx), None);
                language_registry
                    .language_for_file(&blob, None, cx)
                    .and_then(|id| language_registry.language_name_for_id(id))
                    .map(|name| name.to_string())
            })
        });

        assert_eq!(
            languages.each_ref().map(|name| name.as_deref()),
            [
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSON"),
                Some("JSONC"),
                Some("JSONC"),
            ]
        );
    }

    #[gpui::test]
    async fn test_reveal_file_preserves_header_position(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);

            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });

        let fs = project::FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.txt": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            commit_timestamp: 0,
            author_email: "dino@zed.dev".into(),
            author_name: "dino".into(),
        };

        let make_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let commit_diff = CommitDiff {
            files: vec![make_file("a.txt"), make_file("b.txt"), make_file("c.txt")],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.txt").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.txt").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            // Assert that the `Block::BufferHeader` for b.txt is at the viewport top.
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // Confirm that, even though the revealed file's hunks were
                    // added first to the multibuffer, the final order is
                    // unaffected by this.
                    assert_eq!(
                        display_snapshot
                            .blocks_in_range(DisplayRow(0)..max_display_row)
                            .filter_map(|(_display_row, block)| match block {
                                Block::BufferHeader { excerpt, .. } => {
                                    let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                    let file = buffer.file()?;
                                    Some(file.path().as_unix_str().to_owned())
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>(),
                        ["a.txt", "b.txt", "c.txt"]
                    );

                    let (display_row, anchor) = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::BufferHeader { excerpt, .. } => {
                                let buffer = excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path)
                                    .then_some((display_row, excerpt.start_anchor))
                            }
                            _ => None,
                        })
                        .expect("b.txt should have a file header");

                    // Assert that the editor's scroll is anchored to the buffer
                    // header block for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!((scroll_position.y - display_row.as_f64()).abs() < 0.001);

                    // Assert that the editor's cursor is at the first excerpt
                    // of the revealed file.
                    let selections = editor.selections.all::<language::Point>(&display_snapshot);
                    let selection = selections.first().expect("should have one selection");
                    let expected_point = multi_buffer::ToPoint::to_point(
                        &anchor,
                        display_snapshot.buffer_snapshot(),
                    );
                    assert_eq!(selections.len(), 1);
                    assert_eq!(selection.start, expected_point);
                    assert_eq!(selection.end, expected_point);
                });
            });
        });
    }

    #[gpui::test]
    async fn test_reveal_binary_file_preserves_folded_header_position(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "a.txt": "",
                "b.bin": "",
                "c.txt": "",
            }),
        )
        .await;

        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));

        let workspace = multi_workspace.read_with(cx, |multi_workspace, _cx| {
            multi_workspace.workspace().clone()
        });
        cx.run_until_parked();

        let repository = project
            .read_with(cx, |project, cx| project.active_repository(cx))
            .expect("project should have a repository");

        let commit_details = CommitDetails {
            sha: "a".repeat(40).into(),
            message: "commit message".into(),
            ..Default::default()
        };

        let make_text_file = |name: &str| {
            let old_text = (0..80)
                .map(|row| format!("{name}: original line {row}\n"))
                .collect::<String>();
            let new_text = (0..80)
                .map(|row| format!("{name}: changed line {row}\n"))
                .collect::<String>();

            CommitFile {
                path: RepoPath::new(name).expect("should be valid repository path"),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }
        };

        let binary_file = CommitFile {
            path: RepoPath::new("b.bin").expect("should be valid repository path"),
            old_text: Some(String::new()),
            new_text: Some(String::new()),
            is_binary: true,
        };

        let commit_diff = CommitDiff {
            files: vec![
                make_text_file("a.txt"),
                binary_file,
                make_text_file("c.txt"),
            ],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let project = workspace.project().clone();
            let options = CommitViewOptions {
                reveal_file: Some(RepoPath::new("b.bin").unwrap()),
                ..Default::default()
            };

            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit_details,
                    commit_diff,
                    repository,
                    project,
                    workspace_entity,
                    options,
                    window,
                    cx,
                )
            });

            workspace.active_pane().update(cx, |pane, cx| {
                pane.add_item(Box::new(commit_view.clone()), true, true, None, window, cx);
            });

            commit_view
        });
        cx.run_until_parked();

        let target_path = RepoPath::new("b.bin").expect("should be valid repository path");
        commit_view.update(cx, |commit_view, cx| {
            commit_view.editor.update(cx, |editor, cx| {
                editor.rhs_editor().update(cx, |editor, cx| {
                    let multi_buffer = editor.buffer().read(cx);
                    let multi_buffer_snapshot = multi_buffer.snapshot(cx);
                    let display_snapshot = editor.display_snapshot(cx);
                    let max_display_row = display_snapshot.max_point().row();

                    // A folded buffer is displayed as a `Block::FoldedBuffer`
                    // instead of a `Block::BufferHeader`, so finding one for
                    // the revealed file also confirms that it was folded.
                    let display_row = display_snapshot
                        .blocks_in_range(DisplayRow(0)..max_display_row)
                        .find_map(|(display_row, block)| match block {
                            Block::FoldedBuffer { first_excerpt, .. } => {
                                let buffer = first_excerpt.buffer(&multi_buffer_snapshot);
                                let file = buffer.file()?;

                                (file.path().as_ref() == &*target_path).then_some(display_row)
                            }
                            _ => None,
                        })
                        .expect("b.bin should be folded");

                    // Confirm that a.txt was inserted before the revealed file,
                    // otherwise the scroll position would trivially match.
                    assert!(display_row > DisplayRow(0));

                    // Assert that the editor's scroll is anchored to the folded
                    // buffer header for the revealed file.
                    let scroll_position = editor.scroll_position(cx);
                    assert!(
                        (scroll_position.y - display_row.as_f64()).abs() < 0.001,
                        "folded header is at row {}, but the scroll position is {}",
                        display_row.as_f64(),
                        scroll_position.y,
                    );
                });
            });
        });
    }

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

    #[gpui::test]
    async fn test_commit_view_whitespace_diff_modes_and_case_15b(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Whitespace diff test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![
                CommitFile {
                    path: RepoPath::new("a_whitespace.rs").unwrap(),
                    old_text: Some("fn foo() {}\n".into()),
                    new_text: Some("    fn foo() {}  \n".into()),
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("b_process.rs").unwrap(),
                    old_text: Some(
                        "fn process() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n}\n"
                            .into(),
                    ),
                    new_text: Some(
                        "fn process() {\n        let a = 1;\n        let b = 20;\n        let c = 3;\n}\n"
                            .into(),
                    ),
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("c_deleted_empty.rs").unwrap(),
                    old_text: Some("".into()),
                    new_text: None,
                    is_binary: false,
                },
            ],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();

        // In default `None` mode: all 3 files present, 1+3=4 additions, 1+3=4 deletions.
        commit_view.read_with(cx, |view, cx| {
            assert_eq!(view.calculate_changed_lines(cx), (4, 4));
            assert_eq!(view.multibuffer.read(cx).all_buffers().len(), 3);
        });

        // Switch to `TrimWhitespace`: a_whitespace.rs hides, b_process.rs narrows to (1, 1),
        // and c_deleted_empty.rs stays visible (Case 15b).
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::TrimWhitespace);
                });
            });
        });
        cx.run_until_parked();

        commit_view.read_with(cx, |view, cx| {
            assert_eq!(view.calculate_changed_lines(cx), (1, 1));
            let mut paths = view
                .multibuffer
                .read(cx)
                .all_buffers()
                .into_iter()
                .filter_map(|buffer| {
                    buffer
                        .read(cx)
                        .file()
                        .map(|file| file.path().as_unix_str().to_string())
                })
                .collect::<Vec<_>>();
            paths.sort();
            assert_eq!(
                paths,
                vec!["b_process.rs".to_string(), "c_deleted_empty.rs".to_string()]
            );
        });

        // Switching back to `None` restores `a_whitespace.rs`.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::None);
                });
            });
        });
        cx.run_until_parked();

        commit_view.read_with(cx, |view, cx| {
            assert_eq!(view.calculate_changed_lines(cx), (4, 4));
            assert_eq!(view.multibuffer.read(cx).all_buffers().len(), 3);
        });
    }

    /// Splitting a commit tab gives the new pane its own whitespace mode: a
    /// mode chosen in either pane applies to that pane only, and a pane split
    /// before the commit finished loading still receives every file.
    #[gpui::test]
    async fn test_split_commit_panes_keep_their_own_whitespace_mode(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Split whitespace test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![
                CommitFile {
                    path: RepoPath::new("a_whitespace.rs").unwrap(),
                    old_text: Some("fn foo() {}\n".into()),
                    new_text: Some("    fn foo() {}  \n".into()),
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("b_process.rs").unwrap(),
                    old_text: Some("fn process() {\n    let b = 2;\n}\n".into()),
                    new_text: Some("fn process() {\n        let b = 20;\n}\n".into()),
                    is_binary: false,
                },
            ],
            is_shallow_boundary: false,
        };
        let original = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        // Split before the files load.
        let split = original
            .update_in(cx, |view, window, cx| view.clone_on_split(None, window, cx))
            .await
            .expect("commit views can split");
        cx.run_until_parked();

        let shown_paths = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| {
                let mut paths = view
                    .multibuffer
                    .read(cx)
                    .all_buffers()
                    .into_iter()
                    .filter_map(|buffer| {
                        buffer
                            .read(cx)
                            .file()
                            .map(|file| file.path().as_unix_str().to_string())
                    })
                    .collect::<Vec<_>>();
                paths.sort();
                paths
            })
        };
        let filter = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| view.editor.read(cx).whitespace_diff_filter())
        };
        let has_file_statuses = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| {
                view.file_statuses(cx)
                    .is_some_and(|statuses| statuses.len() == 2)
            })
        };
        let both = vec!["a_whitespace.rs".to_string(), "b_process.rs".to_string()];
        assert_eq!(shown_paths(&original, cx), both);
        assert_eq!(
            shown_paths(&split, cx),
            both,
            "files loaded after the split reach the new pane"
        );
        assert!(has_file_statuses(&split, cx));

        let set_mode =
            |view: &Entity<CommitView>, mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
                view.update(cx, |view, cx| {
                    view.editor.update(cx, |editor, cx| {
                        editor.set_whitespace_diff_mode(mode, cx);
                    });
                });
                cx.run_until_parked();
            };
        set_mode(&split, WhitespaceDiffMode::None, cx);
        set_mode(&original, WhitespaceDiffMode::TrimWhitespace, cx);
        assert_eq!(shown_paths(&original, cx), vec!["b_process.rs".to_string()]);
        assert_eq!(
            shown_paths(&split, cx),
            both,
            "a mode chosen in one pane leaves the other pane's files alone"
        );
        assert_eq!(
            filter(&split, cx),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::None)
        );

        original
            .update_in(cx, |view, window, cx| view.clone_on_split(None, window, cx))
            .await
            .expect("commit views can split");
        cx.run_until_parked();
        assert_eq!(
            filter(&original, cx),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::TrimWhitespace),
            "splitting keeps the mode the source pane shows"
        );
        assert_eq!(shown_paths(&original, cx), vec!["b_process.rs".to_string()]);
        assert_eq!(shown_paths(&split, cx), both);
    }

    /// A mode chosen in the view before a file's diff computed it - while the
    /// commit loads, or while the file has no excerpts because the mode hides
    /// every change - must still reach the diff when a project setting keeps
    /// whitespace hidden, and show the file with excerpts for only the hunks
    /// that mode shows.
    #[gpui::test]
    async fn test_commit_view_excerpts_follow_a_mode_the_diff_computes_later(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".zed": { "settings.json": r#"{"whitespace_diff_mode": "ignore_whitespace"}"# },
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        // Trim hides the re-indented first line and shows the spacing change
        // inside the last line; Ignore hides both. The filler keeps the two
        // lines in separate excerpts.
        let filler = "// filler\n".repeat(8);
        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Hidden file whitespace test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![CommitFile {
                path: RepoPath::new("spacing.rs").unwrap(),
                old_text: Some(format!("fn foo() {{}}\n{filler}let a = 1;\n")),
                new_text: Some(format!("    fn foo() {{}}\n{filler}let  a = 1;\n")),
                is_binary: false,
            }],
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });

        let set_mode =
            |view: &Entity<CommitView>, mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
                view.update(cx, |view, cx| {
                    view.editor.update(cx, |editor, cx| {
                        editor.set_whitespace_diff_mode(mode, cx);
                    });
                });
                cx.run_until_parked();
            };
        let shown_text = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text())
        };
        let assert_trim_shown = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            let text = shown_text(view, cx);
            assert!(
                text.contains("let  a = 1;"),
                "the spacing change Trim shows is back: {text:?}"
            );
            assert!(
                !text.contains("fn foo() {}"),
                "the re-indented line Trim hides gets no excerpt: {text:?}"
            );
        };

        // Chosen before the file loads.
        set_mode(&commit_view, WhitespaceDiffMode::TrimWhitespace, cx);
        assert_trim_shown(&commit_view, cx);

        set_mode(&commit_view, WhitespaceDiffMode::IgnoreWhitespace, cx);
        assert_eq!(
            shown_text(&commit_view, cx),
            "",
            "Ignore hides every change in the file"
        );
        set_mode(&commit_view, WhitespaceDiffMode::TrimWhitespace, cx);
        assert_trim_shown(&commit_view, cx);

        // A split pane's own mode reaches the shared diff too.
        set_mode(&commit_view, WhitespaceDiffMode::IgnoreWhitespace, cx);
        let split = commit_view
            .update_in(cx, |view, window, cx| view.clone_on_split(None, window, cx))
            .await
            .expect("commit views can split");
        cx.run_until_parked();
        assert_eq!(shown_text(&split, cx), "");
        set_mode(&split, WhitespaceDiffMode::TrimWhitespace, cx);
        assert_trim_shown(&split, cx);
        assert_eq!(shown_text(&commit_view, cx), "");
    }

    /// A Commit or Stash tab whose whitespace mode hides every change draws no
    /// editor. The whitespace actions must stay in the command palette there,
    /// and Show All Changes must be reachable with the default keymap's Tab
    /// and pressed with Enter, leaving focus in the editor that shows it.
    #[gpui::test]
    async fn test_commit_view_hidden_whitespace_empty_view_is_keyboard_operable(
        cx: &mut TestAppContext,
    ) {
        use gpui::{KeyUpEvent, Keystroke};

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
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::IgnoreWhitespace);
                });
            });
        });

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        for stash in [None, Some(0)] {
            let commit = CommitDetails {
                sha: "0123456789abcdef0123456789abcdef01234567".into(),
                message: "Re-indent a function".into(),
                ..Default::default()
            };
            let commit_diff = CommitDiff {
                files: vec![CommitFile {
                    path: RepoPath::new("ws_only.rs").unwrap(),
                    old_text: Some("fn ws() {}\n".into()),
                    new_text: Some("    fn ws() {}  \n".into()),
                    is_binary: false,
                }],
                is_shallow_boundary: false,
            };
            let commit_view = workspace.update_in(cx, |workspace, window, cx| {
                let workspace_entity = cx.entity();
                let commit_view = cx.new(|cx| {
                    CommitView::new(
                        commit,
                        commit_diff,
                        repository.clone(),
                        project.clone(),
                        workspace_entity,
                        CommitViewOptions {
                            stash,
                            ..Default::default()
                        },
                        window,
                        cx,
                    )
                });
                workspace.add_item_to_active_pane(
                    Box::new(commit_view.clone()),
                    None,
                    true,
                    window,
                    cx,
                );
                commit_view
            });
            cx.run_until_parked();
            cx.focus(&commit_view);

            let shown_text = |cx: &mut VisualTestContext| {
                commit_view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text())
            };
            let view_focused = |cx: &mut VisualTestContext| {
                cx.update(|window, cx| commit_view.read(cx).focus_handle(cx).is_focused(window))
            };
            assert_eq!(shown_text(cx), "", "the only change is hidden whitespace");
            assert!(view_focused(cx), "the empty view holds the tab's focus");
            let available = cx.update(|window, cx| {
                window
                    .available_actions(cx)
                    .iter()
                    .map(|action| action.name())
                    .collect::<Vec<_>>()
            });
            for action in [
                "editor::WhitespaceDiffModeNone",
                "editor::CycleWhitespaceDiffMode",
                "editor::ToggleWhitespaceDiffModeMenu",
            ] {
                assert!(
                    available.contains(&action),
                    "{action} must stay in the command palette while changes are hidden \
                     (stash: {stash:?})"
                );
            }

            cx.simulate_keystrokes("tab");
            assert!(!view_focused(cx), "Tab moves focus to Show All Changes");
            cx.simulate_keystrokes("enter");
            cx.simulate_event(KeyUpEvent {
                keystroke: Keystroke::parse("enter").unwrap(),
            });
            cx.run_until_parked();
            assert!(
                shown_text(cx).contains("    fn ws() {}  "),
                "Enter on Show All Changes shows the change (stash: {stash:?})"
            );
            assert!(view_focused(cx), "focus lands in the editor showing it");

            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.project.all_languages.defaults.whitespace_diff_mode =
                            Some(WhitespaceDiffMode::IgnoreWhitespace);
                    });
                });
            });
            cx.run_until_parked();
        }
    }

    /// A Commit tab whose files' settings give different whitespace modes,
    /// each hiding every change of its file, has no file at the cursor and
    /// no one mode to name. Cycle starts the list over at Show All rather
    /// than moving on from a user default neither file uses.
    #[gpui::test]
    async fn test_commit_view_hidden_files_with_different_modes_cycle_from_the_start(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                "trim": {
                    ".zed": { "settings.json": r#"{"whitespace_diff_mode": "trim_whitespace"}"# },
                },
                "ignore": {
                    ".zed": { "settings.json": r#"{"whitespace_diff_mode": "ignore_whitespace"}"# },
                },
            }),
        )
        .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Re-indent two functions".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: ["trim/a.rs", "ignore/b.rs"]
                .map(|path| CommitFile {
                    path: RepoPath::new(path).expect("valid repository path"),
                    old_text: Some("fn f() {}\n".into()),
                    new_text: Some("    fn f() {}\n".into()),
                    is_binary: false,
                })
                .into(),
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();
        cx.focus(&commit_view);

        assert_eq!(
            commit_view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text()),
            "",
            "each file's own setting hides its only change"
        );
        cx.dispatch_action(editor::CycleWhitespaceDiffMode);
        cx.run_until_parked();
        assert_eq!(
            commit_view.read_with(cx, |view, cx| view.editor.read(cx).whitespace_diff_filter()),
            WhitespaceDiffFilter::Override(WhitespaceDiffMode::None),
            "Cycle starts over at Show All"
        );
    }

    /// A file with more hunks than one batch of excerpts loads in batches.
    /// When the view's mode was chosen before the file loaded, the excerpts
    /// rebuilt for that mode must not be replaced by a later batch built
    /// before the diff had the mode.
    #[gpui::test(iterations = 10)]
    async fn test_commit_view_batched_file_keeps_excerpts_for_the_chosen_mode(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        cx.update(|cx| {
            <dyn project::Fs>::set_global(fs.clone(), cx);
        });
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        // Ninety-nine re-indented functions, each its own hunk, then one
        // changed value: ten batches of excerpts when every hunk shows, so
        // the load yields often enough for a recalculation to finish during
        // it.
        let filler = "// filler\n".repeat(8);
        let mut old_text = String::new();
        let mut new_text = String::new();
        for index in 0..99 {
            old_text.push_str(&format!("fn f{index}() {{}}\n{filler}"));
            new_text.push_str(&format!("    fn f{index}() {{}}\n{filler}"));
        }
        old_text.push_str("let a = 1;\n");
        new_text.push_str("let a = 2;\n");
        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Re-indent and change a value".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![CommitFile {
                path: RepoPath::new("batched.rs").unwrap(),
                old_text: Some(old_text),
                new_text: Some(new_text),
                is_binary: false,
            }],
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        commit_view.update(cx, |view, cx| {
            view.editor.update(cx, |editor, cx| {
                editor.set_whitespace_diff_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            });
        });
        cx.run_until_parked();

        let text =
            commit_view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text());
        assert!(
            text.contains("let a = 2;"),
            "the value change shows: {text:?}"
        );
        assert!(
            !text.contains("fn f"),
            "no re-indented function gets an excerpt: {text:?}"
        );
    }

    #[gpui::test]
    async fn test_commit_view_settings_change_during_initial_load(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });

        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Whitespace diff race test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![
                CommitFile {
                    path: RepoPath::new("ws.rs").unwrap(),
                    old_text: Some("fn foo() {}\n".into()),
                    new_text: Some("    fn foo() {}  \n".into()),
                    is_binary: false,
                },
                CommitFile {
                    path: RepoPath::new("mixed.rs").unwrap(),
                    old_text: Some("let a = 1;\nlet b = 2;\n".into()),
                    new_text: Some("  let a = 1;\n  let b = 20;\n".into()),
                    is_binary: false,
                },
            ],
            is_shallow_boundary: false,
        };

        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });

        // Toggle `whitespace_diff_mode` immediately while `append_commit_file` tasks are in flight.
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.all_languages.defaults.whitespace_diff_mode =
                        Some(WhitespaceDiffMode::TrimWhitespace);
                });
            });
        });
        cx.run_until_parked();

        commit_view.read_with(cx, |view, cx| {
            assert_eq!(view.calculate_changed_lines(cx), (1, 1));
            let paths: Vec<_> = view
                .multibuffer
                .read(cx)
                .all_buffers()
                .into_iter()
                .filter_map(|buffer| {
                    buffer
                        .read(cx)
                        .file()
                        .map(|file| file.path().as_unix_str().to_string())
                })
                .collect();
            assert_eq!(paths, vec!["mixed.rs".to_string()]);
        });
    }

    /// A whitespace setting changed and then changed back while the diff
    /// recalculates for the first change must leave the view showing the
    /// setting it ended on, at whichever step of that recalculation the
    /// change back comes, and must keep following later changes.
    #[gpui::test]
    async fn test_commit_view_shows_a_whitespace_setting_changed_back_during_recalculation(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Whitespace setting reversal test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![CommitFile {
                path: RepoPath::new("ws.rs").unwrap(),
                old_text: Some("fn foo() {}\n".into()),
                new_text: Some("    fn foo() {}\n".into()),
                is_binary: false,
            }],
            is_shallow_boundary: false,
        };
        let commit_view = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();

        let set_mode = |mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.project.all_languages.defaults.whitespace_diff_mode = Some(mode);
                    });
                });
            });
        };
        let shown_text = |cx: &mut VisualTestContext| {
            commit_view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text())
        };
        let recalculating = |cx: &mut VisualTestContext| {
            commit_view.read_with(cx, |view, _| {
                view.loaded_files.first().is_some_and(|file| {
                    file.recalculation
                        .borrow()
                        .as_ref()
                        .is_some_and(|task| task.peek().is_none())
                })
            })
        };
        assert!(
            shown_text(cx).contains("    fn foo() {}"),
            "Show All shows the re-indented line: {:?}",
            shown_text(cx)
        );

        for steps in 0.. {
            set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            while !recalculating(cx) {
                assert!(
                    cx.executor().tick(),
                    "the diff starts recalculating for Ignore"
                );
            }
            let mut recalculated_before_the_change_back = false;
            for _ in 0..steps {
                if !recalculating(cx) {
                    recalculated_before_the_change_back = true;
                    break;
                }
                cx.executor().tick();
            }
            set_mode(WhitespaceDiffMode::None, cx);
            cx.run_until_parked();

            assert!(
                shown_text(cx).contains("    fn foo() {}"),
                "changed back {steps} steps into the recalculation, the view shows \
                 the Show All setting it ended on: {:?}",
                shown_text(cx)
            );
            commit_view.read_with(cx, |view, cx| {
                let file = view.loaded_files.first().expect("the commit has one file");
                assert_eq!(
                    file.diff.read(cx).snapshot(cx).whitespace_diff_mode(),
                    WhitespaceDiffMode::None,
                    "changed back {steps} steps into the recalculation, the diff holds \
                     the Show All setting it ended on"
                );
            });
            set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
            cx.run_until_parked();
            assert_eq!(
                shown_text(cx),
                "",
                "after changing back {steps} steps into the recalculation, a later \
                 Ignore still hides the re-indented line"
            );
            set_mode(WhitespaceDiffMode::None, cx);
            cx.run_until_parked();

            if recalculated_before_the_change_back {
                break;
            }
        }
    }

    /// A Commit pane split while the diff it shares holds a recalculation for
    /// a whitespace setting already changed back must show the setting it
    /// ended on, not the excerpts that recalculation gives, and keep following
    /// later changes.
    #[gpui::test]
    async fn test_split_commit_pane_shows_the_setting_changed_back_during_recalculation(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ ".git": {} }))
            .await;
        let project = Project::test(fs, [Path::new(path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("project should have a repository")
        });
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace.read_with(&*cx, |multi, _| multi.workspace().clone());

        let commit = CommitDetails {
            sha: "0123456789abcdef0123456789abcdef01234567".into(),
            message: "Split during whitespace setting reversal test".into(),
            ..Default::default()
        };
        let commit_diff = CommitDiff {
            files: vec![CommitFile {
                path: RepoPath::new("ws.rs").unwrap(),
                old_text: Some("fn foo() {}\n".into()),
                new_text: Some("    fn foo() {}\n".into()),
                is_binary: false,
            }],
            is_shallow_boundary: false,
        };
        let original = workspace.update_in(cx, |workspace, window, cx| {
            let workspace_entity = cx.entity();
            let commit_view = cx.new(|cx| {
                CommitView::new(
                    commit,
                    commit_diff,
                    repository,
                    project.clone(),
                    workspace_entity,
                    CommitViewOptions::default(),
                    window,
                    cx,
                )
            });
            workspace.add_item_to_active_pane(
                Box::new(commit_view.clone()),
                None,
                true,
                window,
                cx,
            );
            commit_view
        });
        cx.run_until_parked();

        let set_mode = |mode: WhitespaceDiffMode, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                SettingsStore::update_global(cx, |store, cx| {
                    store.update_user_settings(cx, |settings| {
                        settings.project.all_languages.defaults.whitespace_diff_mode = Some(mode);
                    });
                });
            });
        };
        let shown_text = |view: &Entity<CommitView>, cx: &mut VisualTestContext| {
            view.read_with(cx, |view, cx| view.multibuffer.read(cx).snapshot(cx).text())
        };
        let shared_diff_mode = |cx: &mut VisualTestContext| {
            original.read_with(cx, |view, cx| {
                view.loaded_files
                    .first()
                    .expect("the commit has one file")
                    .diff
                    .read(cx)
                    .snapshot(cx)
                    .whitespace_diff_mode()
            })
        };
        assert!(shown_text(&original, cx).contains("    fn foo() {}"));

        set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
        while shared_diff_mode(cx) != WhitespaceDiffMode::IgnoreWhitespace {
            assert!(
                cx.executor().tick(),
                "the recalculation for Ignore lands in the shared diff"
            );
        }
        set_mode(WhitespaceDiffMode::None, cx);
        original.read_with(cx, |view, _| {
            assert_eq!(
                view.loaded_files
                    .first()
                    .map(|file| file.last_whitespace_diff_mode),
                Some(WhitespaceDiffMode::None),
                "the pane being split has not shown the Ignore recalculation"
            );
        });

        let split = original
            .update_in(cx, |view, window, cx| view.clone_on_split(None, window, cx))
            .await
            .expect("commit views can split");
        assert_eq!(
            shown_text(&split, cx),
            "",
            "the new pane is built from the shared diff's Ignore hunks"
        );
        cx.run_until_parked();
        assert_eq!(shared_diff_mode(cx), WhitespaceDiffMode::None);
        assert!(
            shown_text(&split, cx).contains("    fn foo() {}"),
            "the new pane shows the Show All setting it ended on: {:?}",
            shown_text(&split, cx)
        );
        assert!(shown_text(&original, cx).contains("    fn foo() {}"));

        set_mode(WhitespaceDiffMode::IgnoreWhitespace, cx);
        cx.run_until_parked();
        assert_eq!(shown_text(&split, cx), "", "a later Ignore hides the line");
        set_mode(WhitespaceDiffMode::None, cx);
        cx.run_until_parked();
        assert!(
            shown_text(&split, cx).contains("    fn foo() {}"),
            "a later Show All shows the line again"
        );
    }
}
