use anyhow::Result;
use buffer_diff::BufferDiff;
use collections::{HashMap, HashSet};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture};
use git::{
    repository::{RepoPath, SubmoduleDiffContent},
    status::{DiffTreeType, FileStatus, StatusCode, TrackedStatus, TreeDiff, TreeDiffStatus},
};
use gpui::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, SharedString, Subscription,
    Task, WeakEntity,
};

use language::{Buffer, Capability};
use std::sync::Arc;
use sum_tree::SumTree;
use text::BufferId;
use util::{ResultExt, paths::PathStyle};
use ztracing::instrument;

use crate::{
    ConflictSet,
    git_store::{
        GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositoryId, RepositorySnapshot,
        StatusEntry,
    },
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DiffBase {
    Head,
    Index,
    Staged,
    Merge { base_ref: SharedString },
}

impl DiffBase {
    pub fn is_merge_base(&self) -> bool {
        matches!(self, DiffBase::Merge { .. })
    }
}

pub struct DiffBufferList {
    diff_base: DiffBase,
    repo: Option<Entity<Repository>>,
    git_store: WeakEntity<GitStore>,
    committed_tree_diff: Option<TreeDiff>,
    tree_diff: Option<TreeDiff>,
    statuses_by_path: Option<SumTree<StatusEntry>>,
    tree_diff_base_task: Option<Task<()>>,
    tree_diff_error: Option<SharedString>,
    _subscription: Subscription,
    update_needed: postage::watch::Sender<()>,
    _task: Task<()>,
}

pub enum BranchDiffEvent {
    FileListChanged,
    DiffBaseChanged,
}

impl EventEmitter<BranchDiffEvent> for DiffBufferList {}

impl DiffBufferList {
    pub fn new(
        source: DiffBase,
        git_store: Entity<GitStore>,
        repo: Option<Entity<Repository>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let repo = repo.or_else(|| git_store.read(cx).active_repository());
        let git_store_subscription = cx.subscribe(&git_store, move |this, _, event, cx| {
            let should_update = match event {
                GitStoreEvent::ActiveRepositoryChanged(new_repo_id) => {
                    this.repo.is_none() && new_repo_id.is_some()
                }
                GitStoreEvent::RepositoryUpdated(
                    event_repo_id,
                    RepositoryEvent::StatusesChanged
                    | RepositoryEvent::HeadChanged
                    | RepositoryEvent::BranchListChanged,
                    _,
                ) => this
                    .repo
                    .as_ref()
                    .is_some_and(|repo| repo.read(cx).snapshot().id == *event_repo_id),
                _ => false,
            };

            if should_update {
                // Merge-base lists refresh after the tree diff reloads; other
                // bases have no tree diff, so notify consumers immediately.
                if !this.diff_base.is_merge_base() {
                    cx.emit(BranchDiffEvent::FileListChanged);
                }
                *this.update_needed.borrow_mut() = ();
            }
        });

        let (send, recv) = postage::watch::channel::<()>();
        let worker =
            cx.spawn(async move |this, cx| Self::handle_status_updates(this, recv, cx).await);

        Self {
            diff_base: source,
            repo,
            git_store: git_store.downgrade(),
            committed_tree_diff: None,
            tree_diff: None,
            statuses_by_path: None,
            tree_diff_base_task: None,
            tree_diff_error: None,
            _subscription: git_store_subscription,
            _task: worker,
            update_needed: send,
        }
    }

    pub fn diff_base(&self) -> &DiffBase {
        &self.diff_base
    }

    pub fn set_repo(&mut self, repo: Option<Entity<Repository>>, cx: &mut Context<Self>) {
        let same_repo = match (self.repo.as_ref(), repo.as_ref()) {
            (Some(current), Some(new)) => current.read(cx).id == new.read(cx).id,
            (None, None) => true,
            _ => false,
        };
        if same_repo {
            return;
        }

        self.repo = repo;
        self.committed_tree_diff = None;
        self.tree_diff = None;
        self.statuses_by_path = None;
        self.tree_diff_base_task = None;
        self.tree_diff_error = None;
        cx.emit(BranchDiffEvent::FileListChanged);
        *self.update_needed.borrow_mut() = ();
    }

    pub fn set_diff_base(&mut self, diff_base: DiffBase, cx: &mut Context<Self>) {
        if self.diff_base == diff_base {
            *self.update_needed.borrow_mut() = ();
            return;
        }

        self.committed_tree_diff = None;
        self.tree_diff = None;
        self.statuses_by_path = None;
        self.tree_diff_base_task = None;
        self.tree_diff_error = None;
        self.diff_base = diff_base;

        cx.emit(BranchDiffEvent::DiffBaseChanged);
        *self.update_needed.borrow_mut() = ();
    }

    pub async fn handle_status_updates(
        this: WeakEntity<Self>,
        mut recv: postage::watch::Receiver<()>,
        cx: &mut AsyncApp,
    ) {
        this.update(cx, |this, cx| this.spawn_reload_tree_diff(cx))
            .log_err();
        while recv.next().await.is_some() {
            let Ok(()) = this.update(cx, |this, cx| {
                if this.repo.is_none() {
                    this.repo = this
                        .git_store
                        .upgrade()
                        .and_then(|git_store| git_store.read(cx).active_repository());
                }
                this.spawn_reload_tree_diff(cx);
            }) else {
                return;
            };
        }
    }

    pub fn status_for_buffer_id(&self, buffer_id: BufferId, cx: &App) -> Option<FileStatus> {
        let git_store = self.git_store.upgrade()?;
        let (repo, path) = git_store
            .read(cx)
            .repository_and_path_for_buffer_id(buffer_id, cx)?;
        (self.repo() == Some(&repo))
            .then(|| self.status_for_path(&path, cx))
            .flatten()
    }

    pub fn status_for_path(&self, path: &RepoPath, cx: &App) -> Option<FileStatus> {
        let repo_status = self
            .repo
            .as_ref()
            .and_then(|repo| repo.read(cx).status_for_path(path))
            .map(|entry| entry.status);
        if repo_status.is_some_and(|status| {
            status_overrides_tree(
                status,
                self.committed_tree_diff
                    .as_ref()
                    .and_then(|diff| diff.entries.get(path)),
            )
        }) {
            return repo_status;
        }
        self.tree_diff
            .as_ref()
            .and_then(|diff| diff.entries.get(path))
            .map(diff_status_to_file_status)
    }

    pub fn statuses_by_path(&self) -> Option<SumTree<StatusEntry>> {
        self.statuses_by_path.clone()
    }

    pub fn base_oid_for_path(&self, path: &RepoPath) -> Option<Option<git::Oid>> {
        let status = self
            .tree_diff
            .as_ref()
            .and_then(|diff| diff.entries.get(path))
            .or_else(|| {
                self.committed_tree_diff
                    .as_ref()
                    .and_then(|diff| diff.entries.get(path))
            })?;
        Some(match status {
            TreeDiffStatus::Added => None,
            TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old } => Some(*old),
        })
    }

    fn spawn_reload_tree_diff(&mut self, cx: &mut Context<Self>) {
        if !self.diff_base.is_merge_base() {
            return;
        }

        let task = cx.spawn(async move |this, cx| {
            let Err(error) = Self::reload_tree_diff(this.clone(), cx).await else {
                return;
            };
            log::error!("failed to load tree diff: {error:#}");
            let error = SharedString::from(format!("{error:#}"));
            this.update(cx, |this, cx| {
                // Reloads retry on every status change. Announcing the same
                // failure each time would refresh every consumer, including
                // editor gutters when this is the display diff.
                if this.tree_diff_error.as_ref() != Some(&error) {
                    this.tree_diff_error = Some(error);
                    cx.emit(BranchDiffEvent::FileListChanged);
                }
            })
            .log_err();
        });

        self.tree_diff_base_task = Some(task);
        cx.notify();
    }

    /// The error from the last failed tree diff reload, such as a base ref
    /// that no longer exists.
    pub fn tree_diff_error(&self) -> Option<&SharedString> {
        self.tree_diff_error.as_ref()
    }

    /// Whether a merge-base list is still waiting for its first tree diff, so
    /// `load_buffers` can't list any files yet.
    pub fn is_awaiting_tree_diff(&self) -> bool {
        self.diff_base.is_merge_base()
            && self.repo.is_some()
            && self.tree_diff.is_none()
            && self.tree_diff_error.is_none()
    }

    pub fn is_tree_base_loading(&self) -> bool {
        self.tree_diff_base_task
            .as_ref()
            .is_some_and(|task| !task.is_ready())
    }

    pub async fn reload_tree_diff(this: WeakEntity<Self>, cx: &mut AsyncApp) -> Result<()> {
        let tasks = this.update(cx, |this, cx| {
            let DiffBase::Merge { base_ref } = this.diff_base.clone() else {
                return None;
            };
            let Some(repo) = this.repo.as_ref() else {
                this.committed_tree_diff.take();
                this.tree_diff.take();
                this.statuses_by_path.take();
                return None;
            };
            Some(repo.update(cx, |repo, cx| {
                (
                    repo.diff_tree(
                        DiffTreeType::MergeBase {
                            base: base_ref.clone(),
                            head: "HEAD".into(),
                        },
                        cx,
                    ),
                    repo.diff_tree(DiffTreeType::MergeBaseWithWorktree { base: base_ref }, cx),
                )
            }))
        })?;
        let Some((committed_task, worktree_task)) = tasks else {
            return Ok(());
        };

        let (committed_tree_diff, tree_diff) = futures::try_join!(committed_task, worktree_task)?;
        let committed_tree_diff = committed_tree_diff?;
        let tree_diff = tree_diff?;
        this.update(cx, |this, cx| {
            let statuses_by_path = this.repo.as_ref().map(|repo| {
                build_statuses(&repo.read(cx).snapshot, &committed_tree_diff, &tree_diff)
            });
            this.committed_tree_diff = Some(committed_tree_diff);
            this.tree_diff = Some(tree_diff);
            this.statuses_by_path = statuses_by_path;
            this.tree_diff_error = None;
            cx.emit(BranchDiffEvent::FileListChanged);
            cx.notify();
        })
    }

    pub fn repo(&self) -> Option<&Entity<Repository>> {
        self.repo.as_ref()
    }

    #[instrument(skip_all)]
    pub fn load_buffers(&mut self, cx: &mut Context<Self>) -> Vec<DiffBuffer> {
        let mut output = Vec::default();
        let Some(repo) = self.repo.clone() else {
            return output;
        };
        if self.diff_base.is_merge_base() && self.tree_diff.is_none() {
            return output;
        }

        let Some(git_store) = self.git_store.upgrade() else {
            return output;
        };
        {
            let mut seen = HashSet::default();

            for item in repo.read(cx).cached_status() {
                let status = match self.diff_base {
                    DiffBase::Head => Some(item.status),
                    DiffBase::Index => item.status.staging().has_unstaged().then_some(item.status),
                    DiffBase::Staged => item.status.staging().has_staged().then_some(item.status),
                    DiffBase::Merge { .. } => status_overrides_tree(
                        item.status,
                        self.committed_tree_diff
                            .as_ref()
                            .and_then(|diff| diff.entries.get(&item.repo_path)),
                    )
                    .then_some(item.status),
                };
                let Some(status) = status.filter(|status| status.has_changes()) else {
                    continue;
                };
                seen.insert(item.repo_path.clone());

                let Some(project_path) =
                    repo.read(cx).repo_path_to_project_path(&item.repo_path, cx)
                else {
                    continue;
                };
                let branch_diff = self
                    .tree_diff
                    .as_ref()
                    .and_then(|tree| tree.entries.get(&item.repo_path))
                    .cloned();
                let task = Self::load_buffer(
                    self.diff_base.clone(),
                    branch_diff,
                    item.repo_path.clone(),
                    project_path,
                    repo.clone(),
                    git_store.clone(),
                    cx,
                );

                output.push(DiffBuffer {
                    repo_path: item.repo_path,
                    load: task,
                    file_status: status,
                });
            }
            let Some(tree_diff) = self.tree_diff.as_ref() else {
                output.sort_by(|left, right| left.repo_path.cmp(&right.repo_path));
                return output;
            };

            for (path, branch_diff) in tree_diff.entries.iter() {
                if seen.contains(path) {
                    continue;
                }

                let Some(project_path) = repo.read(cx).repo_path_to_project_path(path, cx) else {
                    continue;
                };
                let task = Self::load_buffer(
                    self.diff_base.clone(),
                    Some(branch_diff.clone()),
                    path.clone(),
                    project_path,
                    repo.clone(),
                    git_store.clone(),
                    cx,
                );

                output.push(DiffBuffer {
                    repo_path: path.clone(),
                    load: task,
                    file_status: diff_status_to_file_status(branch_diff),
                });
            }
        }
        output.sort_by(|left, right| left.repo_path.cmp(&right.repo_path));
        output
    }

    #[instrument(skip_all)]
    fn load_buffer(
        diff_base: DiffBase,
        branch_diff: Option<git::status::TreeDiffStatus>,
        repo_path: RepoPath,
        project_path: crate::ProjectPath,
        repo: Entity<Repository>,
        git_store: Entity<GitStore>,
        cx: &Context<Self>,
    ) -> LocalBoxFuture<'static, Result<LoadedDiffBuffer>> {
        let mut cx = cx.to_async();
        async move {
            let load_conflict_set = diff_base != DiffBase::Staged;
            load_diff_buffer(
                diff_base,
                branch_diff,
                repo_path,
                project_path,
                repo,
                git_store,
                load_conflict_set,
                &mut cx,
            )
            .await
        }
        .boxed_local()
    }
}

const SUBPROJECT_COMMIT_PREFIX: &str = "Subproject commit ";

fn buffer_starts_with_subproject_commit(buffer: &Buffer) -> bool {
    buffer
        .chars()
        .take(SUBPROJECT_COMMIT_PREFIX.len())
        .eq(SUBPROJECT_COMMIT_PREFIX.chars())
}

pub async fn load_diff_buffer(
    diff_base: DiffBase,
    branch_diff: Option<TreeDiffStatus>,
    repo_path: RepoPath,
    project_path: crate::ProjectPath,
    repo: Entity<Repository>,
    git_store: Entity<GitStore>,
    load_conflict_set: bool,
    cx: &mut AsyncApp,
) -> Result<LoadedDiffBuffer> {
    let (entry_is_dir, entry_is_missing) = git_store.read_with(cx, |git_store, cx| match git_store
        .worktree_store
        .read(cx)
        .worktree_for_id(project_path.worktree_id, cx)
    {
        Some(worktree) => match worktree.read(cx).entry_for_path(&project_path.path) {
            Some(entry) => (entry.is_dir(), false),
            None => (false, true),
        },
        None => (false, false),
    });
    if entry_is_dir {
        let submodule = repo
            .read_with(cx, |repo, cx| {
                repo.load_submodule_diff(repo_path.clone(), cx)
            })
            .await?;
        if let Some(submodule) = submodule {
            let repository_id = repo.read_with(cx, |repo, _| repo.id);
            return build_submodule_diff_buffer(
                repository_id,
                &repo_path,
                &project_path,
                &diff_base,
                branch_diff.as_ref(),
                submodule,
                &git_store,
                cx,
            )
            .await;
        }
    }

    let buffer = match git_store
        .update(cx, |git_store, cx| {
            git_store.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store.open_buffer(project_path.clone(), cx)
            })
        })
        .await
    {
        Ok(buffer) => buffer,
        Err(open_error) => {
            if let Some(submodule) = repo
                .read_with(cx, |repo, cx| {
                    repo.load_submodule_diff(repo_path.clone(), cx)
                })
                .await
                .log_err()
                .flatten()
            {
                let repository_id = repo.read_with(cx, |repo, _| repo.id);
                return build_submodule_diff_buffer(
                    repository_id,
                    &repo_path,
                    &project_path,
                    &diff_base,
                    branch_diff.as_ref(),
                    submodule,
                    &git_store,
                    cx,
                )
                .await;
            }
            return Err(open_error);
        }
    };

    let main_buffer = buffer.clone();
    let (display_buffer, changes) = match diff_base {
        DiffBase::Head => {
            let diff = git_store
                .update(cx, |git_store, cx| {
                    git_store.open_uncommitted_diff(buffer.clone(), cx)
                })
                .await?;
            (buffer, diff)
        }
        DiffBase::Index => {
            let diff = git_store
                .update(cx, |git_store, cx| {
                    git_store.open_unstaged_diff(buffer.clone(), cx)
                })
                .await?;
            (buffer, diff)
        }
        DiffBase::Staged => {
            let (diff, index_buffer) = git_store
                .update(cx, |git_store, cx| {
                    git_store.open_staged_diff(buffer.clone(), cx)
                })
                .await?;
            (index_buffer, diff)
        }
        DiffBase::Merge { .. } => {
            let diff = if let Some(entry) = branch_diff.as_ref() {
                let oid = match entry {
                    TreeDiffStatus::Added => None,
                    TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old } => {
                        Some(*old)
                    }
                };
                git_store
                    .update(cx, |git_store, cx| {
                        git_store.open_diff_since(oid, buffer.clone(), repo.clone(), cx)
                    })
                    .await?
            } else {
                git_store
                    .update(cx, |git_store, cx| {
                        git_store.open_uncommitted_diff(buffer.clone(), cx)
                    })
                    .await?
            };
            (buffer, diff)
        }
    };

    // Deleted submodules have no directory on disk, so they reach here through
    // the batched `load_revisions` path (which avoids per-file git subprocesses
    // when many regular files are deleted). Only probe `load_submodule_diff`
    // when the loaded git text actually begins with `Subproject commit `.
    if entry_is_missing {
        let looks_like_submodule = changes.read_with(cx, |diff, cx| {
            diff.base_text_exists()
                && buffer_starts_with_subproject_commit(diff.base_text_buffer().read(cx))
        }) || display_buffer
            .read_with(cx, |buffer, _| buffer_starts_with_subproject_commit(buffer));
        if looks_like_submodule
            && let Some(submodule) = repo
                .read_with(cx, |repo, cx| {
                    repo.load_submodule_diff(repo_path.clone(), cx)
                })
                .await
                .log_err()
                .flatten()
        {
            let repository_id = repo.read_with(cx, |repo, _| repo.id);
            return build_submodule_diff_buffer(
                repository_id,
                &repo_path,
                &project_path,
                &diff_base,
                branch_diff.as_ref(),
                submodule,
                &git_store,
                cx,
            )
            .await;
        }
    }

    let conflict_set = if load_conflict_set {
        Some(
            git_store
                .update(cx, |git_store, cx| {
                    git_store.open_conflict_set(main_buffer.clone(), cx)
                })
                .await,
        )
    } else {
        None
    };
    Ok(LoadedDiffBuffer {
        display_buffer,
        main_buffer,
        diff: changes,
        conflict_set,
        is_submodule: false,
    })
}

async fn get_or_create_submodule_buffer(
    git_store: &Entity<GitStore>,
    repository_id: RepositoryId,
    repo_path: &RepoPath,
    is_index_buffer: bool,
    text: &str,
    file: Arc<dyn language::File>,
    cx: &mut AsyncApp,
) -> Entity<Buffer> {
    let key = (repository_id, repo_path.clone(), is_index_buffer);
    let existing = git_store.update(cx, |git_store, cx| {
        git_store
            .submodule_buffers
            .retain(|_, weak| weak.upgrade().is_some());
        git_store
            .submodule_buffers
            .get(&key)
            .and_then(|weak| weak.upgrade())
            .inspect(|buffer| {
                buffer.update(cx, |buffer, cx| buffer.file_updated(file.clone(), cx));
            })
    });

    if let Some(buffer) = existing {
        if buffer.read_with(cx, |buffer, _| buffer.text() != text) {
            let text_diff = buffer
                .update(cx, |buffer, cx| buffer.diff(text.to_string(), cx))
                .await;
            let edited = buffer
                .update(cx, |buffer, cx| {
                    buffer.snapshot_with_edits(text_diff.edits, cx)
                })
                .await;
            buffer.update(cx, |buffer, cx| {
                buffer.fast_forward(edited, cx);
            });
        }
        return buffer;
    }

    let buffer = cx.new(|cx| {
        let mut buffer = Buffer::local(text, cx);
        buffer.file_updated(file, cx);
        buffer.set_capability(Capability::ReadOnly, cx);
        buffer
    });
    git_store.update(cx, |git_store, _| {
        git_store.submodule_buffers.insert(key, buffer.downgrade());
    });
    buffer
}

async fn build_submodule_diff_buffer(
    repository_id: RepositoryId,
    repo_path: &RepoPath,
    project_path: &crate::ProjectPath,
    diff_base: &DiffBase,
    branch_diff: Option<&TreeDiffStatus>,
    submodule: SubmoduleDiffContent,
    git_store: &Entity<GitStore>,
    cx: &mut AsyncApp,
) -> Result<LoadedDiffBuffer> {
    let file: Arc<dyn language::File> = git_store.read_with(cx, |git_store, cx| {
        let worktree = git_store
            .worktree_store
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx);
        let path_style = worktree
            .as_ref()
            .map(|worktree| worktree.read(cx).path_style())
            .unwrap_or_else(PathStyle::local);
        let full_path = worktree
            .as_ref()
            .map(|worktree| worktree.read(cx).absolutize(&project_path.path))
            .unwrap_or_else(|| project_path.path.as_std_path().to_path_buf());
        let file_name = project_path
            .path
            .file_name()
            .unwrap_or_default()
            .to_string();
        let is_private = worktree.as_ref().is_some_and(|worktree| {
            let worktree = worktree.read(cx);
            worktree
                .entry_for_path(&project_path.path)
                .map(|entry| entry.is_private)
                .unwrap_or_else(|| {
                    worktree
                        .as_local()
                        .is_some_and(|local| local.is_path_private(&project_path.path))
                })
        });
        Arc::new(super::IndexTextFile {
            path: project_path.path.clone(),
            full_path,
            path_style,
            file_name,
            worktree_id: project_path.worktree_id,
            is_private,
        })
    });

    let worktree_text = submodule.worktree.as_deref().unwrap_or("");
    let main_buffer = get_or_create_submodule_buffer(
        git_store,
        repository_id,
        repo_path,
        false,
        worktree_text,
        file.clone(),
        cx,
    )
    .await;

    let (display_buffer, base_text, secondary_base_text): (
        Entity<Buffer>,
        Option<Arc<str>>,
        Option<Option<Arc<str>>>,
    ) = match diff_base {
        DiffBase::Head => (
            main_buffer.clone(),
            submodule.head.map(Arc::from),
            Some(submodule.index.map(Arc::from)),
        ),
        DiffBase::Index => (main_buffer.clone(), submodule.index.map(Arc::from), None),
        DiffBase::Staged => {
            let index_text = submodule.index.as_deref().unwrap_or("");
            let index_buffer = get_or_create_submodule_buffer(
                git_store,
                repository_id,
                repo_path,
                true,
                index_text,
                file,
                cx,
            )
            .await;
            (index_buffer, submodule.head.map(Arc::from), None)
        }
        DiffBase::Merge { .. } => {
            let base_text = match branch_diff {
                Some(TreeDiffStatus::Added) => None,
                Some(TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old }) => {
                    Some(Arc::from(format!("Subproject commit {old}\n")))
                }
                None => submodule.head.map(Arc::from),
            };
            (
                main_buffer.clone(),
                base_text,
                Some(submodule.index.map(Arc::from)),
            )
        }
    };

    let display_snapshot = display_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let diff = cx.new(|cx| BufferDiff::new(&display_snapshot, None, None, cx));

    if let Some(secondary_base_text) = secondary_base_text {
        let secondary_diff = cx.new(|cx| BufferDiff::new(&display_snapshot, None, None, cx));
        secondary_diff
            .update(cx, |secondary_diff, cx| {
                secondary_diff.set_base_text(secondary_base_text, display_snapshot.text.clone(), cx)
            })
            .await;
        diff.update(cx, |diff, _| {
            diff.set_secondary_diff(secondary_diff);
        });
    }

    diff.update(cx, |diff, cx| {
        diff.set_base_text(base_text, display_snapshot.text.clone(), cx)
    })
    .await;

    Ok(LoadedDiffBuffer {
        display_buffer,
        main_buffer,
        diff,
        conflict_set: None,
        is_submodule: true,
    })
}

fn build_statuses(
    snapshot: &RepositorySnapshot,
    committed_tree_diff: &TreeDiff,
    tree_diff: &TreeDiff,
) -> SumTree<StatusEntry> {
    let mut entries = tree_diff
        .entries
        .iter()
        .map(|(repo_path, status)| {
            (
                repo_path.clone(),
                StatusEntry {
                    repo_path: repo_path.clone(),
                    status: diff_status_to_file_status(status),
                    diff_stat: None,
                    staged_diff_stat: None,
                    unstaged_diff_stat: None,
                },
            )
        })
        .collect::<HashMap<_, _>>();
    for entry in snapshot.statuses_by_path.iter() {
        if status_overrides_tree(
            entry.status,
            committed_tree_diff.entries.get(&entry.repo_path),
        ) {
            entries.insert(entry.repo_path.clone(), entry.clone());
        }
    }
    let mut entries = entries.into_values().collect::<Vec<_>>();
    entries.sort_by(|left, right| left.repo_path.cmp(&right.repo_path));
    SumTree::from_iter(entries, ())
}

fn status_overrides_tree(status: FileStatus, committed_status: Option<&TreeDiffStatus>) -> bool {
    status.is_conflicted()
        || status.is_untracked()
            && !matches!(committed_status, Some(TreeDiffStatus::Deleted { .. }))
}

fn diff_status_to_file_status(branch_diff: &git::status::TreeDiffStatus) -> FileStatus {
    let file_status = match branch_diff {
        git::status::TreeDiffStatus::Added { .. } => FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Added,
            worktree_status: StatusCode::Added,
        }),
        git::status::TreeDiffStatus::Modified { .. } => FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Modified,
            worktree_status: StatusCode::Modified,
        }),
        git::status::TreeDiffStatus::Deleted { .. } => FileStatus::Tracked(TrackedStatus {
            index_status: StatusCode::Deleted,
            worktree_status: StatusCode::Deleted,
        }),
    };
    file_status
}

#[derive(Debug)]
pub struct LoadedDiffBuffer {
    pub display_buffer: Entity<Buffer>,
    /// The worktree buffer. Differs from `display_buffer` for staged diffs,
    /// where the index buffer is displayed.
    /// Must be kept, as `GitStore` drops the buffer's diff state once the
    /// worktree buffer is released.
    pub main_buffer: Entity<Buffer>,
    pub diff: Entity<BufferDiff>,
    pub conflict_set: Option<Entity<ConflictSet>>,
    pub is_submodule: bool,
}

pub struct DiffBuffer {
    pub repo_path: RepoPath,
    pub file_status: FileStatus,
    /// Not started until polled, so the consumer controls load concurrency.
    pub load: LocalBoxFuture<'static, Result<LoadedDiffBuffer>>,
}
