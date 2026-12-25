use anyhow::{Context as _, Result};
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
use util::ResultExt;
use ztracing::instrument;

use crate::{
    ConflictSet,
    git_store::{
        GitStore, GitStoreEvent, Repository, RepositoryEvent, RepositorySnapshot, StatusEntry,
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
            TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old, .. } => Some(*old),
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
    load_conflict_set: bool,
    cx: &mut AsyncApp,
) -> Result<LoadedDiffBuffer> {
    let git_store = repo
        .read_with(cx, |repo, _| repo.git_store())
        .context("git store closed")?;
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
    // A gitlink deleted in a commit may only exist in the merge base. Its
    // object ID names a commit in another repository, so never read it as a blob.
    if diff_base.is_merge_base()
        && matches!(
            branch_diff,
            Some(TreeDiffStatus::Deleted {
                is_submodule: true,
                ..
            })
        )
    {
        let submodule = if repo.read_with(cx, |repo, _| repo.status_for_path(&repo_path).is_some())
        {
            repo.update(cx, |repo, cx| {
                repo.load_submodule_diff(repo_path.clone(), true, cx)
            })
            .await??
            .unwrap_or_default()
        } else {
            SubmoduleDiffContent::default()
        };
        return build_submodule_diff_buffer(
            &project_path,
            &diff_base,
            branch_diff.as_ref(),
            submodule,
            &repo,
            repo_path,
            cx,
        )
        .await;
    }
    let regular = if entry_is_dir {
        None
    } else {
        Some(
            git_store
                .update(cx, |store, cx| {
                    store
                        .buffer_store
                        .update(cx, |store, cx| store.open_buffer(project_path.clone(), cx))
                })
                .await,
        )
    };
    let regular = match regular {
        Some(Ok(buffer)) => {
            let loaded = load_file_diff(
                buffer,
                &diff_base,
                branch_diff.as_ref(),
                &repo,
                &git_store,
                load_conflict_set,
                cx,
            )
            .await?;
            // Deleted gitlinks have no directory. Use the batched revision read to
            // avoid probing each ordinary deletion with another Git command.
            if !entry_is_missing {
                return Ok(loaded);
            }
            let is_gitlink = loaded.diff.read_with(cx, |diff, cx| {
                diff.base_text_exists()
                    && buffer_starts_with_subproject_commit(diff.base_text_buffer().read(cx))
            }) || loaded
                .display_buffer
                .read_with(cx, |buffer, _| buffer_starts_with_subproject_commit(buffer));
            if !is_gitlink {
                return Ok(loaded);
            }
            Ok(loaded)
        }
        Some(Err(error)) => Err(error),
        None => Err(anyhow::anyhow!(
            "{} is a directory",
            repo_path.as_unix_str()
        )),
    };

    let submodule = repo
        .update(cx, |repo, cx| {
            repo.load_submodule_diff(repo_path.clone(), diff_base != DiffBase::Staged, cx)
        })
        .await??;
    let Some(submodule) = submodule else {
        return regular;
    };
    build_submodule_diff_buffer(
        &project_path,
        &diff_base,
        branch_diff.as_ref(),
        submodule,
        &repo,
        repo_path,
        cx,
    )
    .await
}

pub async fn load_file_diff(
    buffer: Entity<Buffer>,
    diff_base: &DiffBase,
    branch_diff: Option<&TreeDiffStatus>,
    repo: &Entity<Repository>,
    git_store: &Entity<GitStore>,
    load_conflict_set: bool,
    cx: &mut AsyncApp,
) -> Result<LoadedDiffBuffer> {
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
            let diff = if let Some(entry) = branch_diff {
                let oid = match entry {
                    TreeDiffStatus::Added => None,
                    TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old, .. } => {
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

async fn build_submodule_diff_buffer(
    project_path: &crate::ProjectPath,
    diff_base: &DiffBase,
    branch_diff: Option<&TreeDiffStatus>,
    submodule: SubmoduleDiffContent,
    repo: &Entity<Repository>,
    repo_path: RepoPath,
    cx: &mut AsyncApp,
) -> Result<LoadedDiffBuffer> {
    let file: Arc<dyn language::File> = repo.read_with(cx, |repo, cx| {
        let git_store = repo.git_store().context("git store closed")?;
        let worktree = git_store
            .read(cx)
            .worktree_store
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx)
            .context("worktree closed")?;
        let worktree = worktree.read(cx);
        let path = &project_path.path;
        let is_private = worktree
            .entry_for_path(path)
            .map(|entry| entry.is_private)
            .unwrap_or_else(|| {
                worktree
                    .as_local()
                    .is_some_and(|local| local.is_path_private(path))
            });
        anyhow::Ok(Arc::new(super::IndexTextFile {
            path: path.clone(),
            full_path: worktree.absolutize(path),
            path_style: worktree.path_style(),
            file_name: path.file_name().unwrap_or_default().to_string(),
            worktree_id: project_path.worktree_id,
            is_private,
        }))
    })?;

    let text = match diff_base {
        DiffBase::Staged => &submodule.index,
        _ => &submodule.worktree,
    };
    let text = text.as_deref().unwrap_or_default();
    // ProjectDiff keeps selection anchors into this buffer across refreshes.
    let display_buffer = repo.update(cx, |repo, cx| {
        let key = (repo_path, *diff_base == DiffBase::Staged);
        if let Some(buffer) = repo
            .submodule_buffers
            .get(&key)
            .and_then(WeakEntity::upgrade)
        {
            buffer.update(cx, |buffer, cx| {
                buffer.file_updated(file, cx);
                if buffer.text() != text {
                    buffer.set_text(text, cx);
                }
            });
            return buffer;
        }
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(text, cx);
            buffer.file_updated(file, cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        repo.submodule_buffers.insert(key, buffer.downgrade());
        buffer
    });
    let base_text = match diff_base {
        DiffBase::Head | DiffBase::Staged => submodule.head.map(Arc::from),
        DiffBase::Index => submodule.index.clone().map(Arc::from),
        DiffBase::Merge { .. } => match branch_diff {
            Some(TreeDiffStatus::Added) => None,
            Some(TreeDiffStatus::Modified { old } | TreeDiffStatus::Deleted { old, .. }) => {
                Some(Arc::from(format!("Subproject commit {old}\n")))
            }
            None => submodule.head.map(Arc::from),
        },
    };

    let display_snapshot = display_buffer.read_with(cx, |buffer, _| buffer.snapshot());
    let diff = cx.new(|cx| BufferDiff::new(&display_snapshot, None, None, cx));

    if matches!(diff_base, DiffBase::Head | DiffBase::Merge { .. }) {
        let secondary_base_text = submodule.index.map(Arc::from);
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
        main_buffer: display_buffer.clone(),
        display_buffer,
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
    /// The worktree buffer. For staged file diffs, this differs from `display_buffer`,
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
