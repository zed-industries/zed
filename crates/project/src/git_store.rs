mod conflict_set;
pub mod diff_buffer_list;
pub mod git_traversal;
pub mod job_debug_queue;
pub mod pending_op;

use crate::{
    Project, ProjectEnvironment, ProjectItem, ProjectPath,
    buffer_store::{BufferStore, BufferStoreEvent},
    project_settings::ProjectSettings,
    trusted_worktrees::{
        PathTrust, TrustedWorktrees, TrustedWorktreesEvent, TrustedWorktreesStore,
    },
    worktree_store::{DeltaClone, WorktreeStore, WorktreeStoreEvent},
};
use anyhow::{Context as _, Result, anyhow, bail};
use askpass::{AskPassDelegate, EncryptedPassword, IKnowWhatIAmDoingAndIHaveReadTheDocs};
use async_lock::Semaphore;
use buffer_diff::{
    BufferDiff, DiffHunk, DiffHunkSecondaryStatus, DiffHunkSelection, DiffOperations, PendingHunk,
    PendingSense, WhitespaceDiffFilter, WhitespaceDiffMode, WhitespaceModePending,
};
use client::ProjectId;
use collections::HashMap;
pub use conflict_set::{ConflictRegion, ConflictSet, ConflictSetSnapshot, ConflictSetUpdate};
use encoding_rs::{ISO_2022_JP, UTF_8, UTF_16BE, UTF_16LE};
use file_content::{decode_text, encode_text};
use fs::{Fs, RemoveOptions};
use futures::{
    FutureExt, SinkExt, Stream, StreamExt,
    channel::{
        mpsc,
        oneshot::{self, Canceled},
    },
    future::{self, BoxFuture, Shared},
    stream::{self, FuturesOrdered, FuturesUnordered},
};
use git::{
    BuildPermalinkParams, GitHostingProviderRegistry, Oid, RunHook,
    blame::Blame,
    parse_git_remote_url,
    repository::{
        Branch, BranchesScanResult, CommitData, CommitDetails, CommitFileStatus, CommitOptions,
        CreateWorktreeTarget, DiffStatType, DiffType, FetchOptions, FileHistoryChangedFileSets,
        GitAccess, GitCommitTemplate, GitRepository, InitialGraphCommitData, LogOrder, LogSource,
        PushOptions, Remote, RemoteCommandOutput, RepoPath, ResetMode, SearchCommitArgs,
        UpstreamTrackingStatus, Worktree as GitWorktree, delete_branch_flag, is_binary_content,
    },
    stash::{GitStash, StashEntry},
    status::{
        self, DiffStat, DiffTreeType, FileStatus, GitSummary, StatusCode, TrackedStatus, TreeDiff,
        TreeDiffStatus, UnmergedStatus, UnmergedStatusCode,
    },
};
use gpui::{
    App, AppContext, AsyncApp, BackgroundExecutor, Context, Entity, EventEmitter, Global,
    SharedString, Subscription, Task, TaskExt, WeakEntity,
};
use language::{
    Anchor, Buffer, BufferEvent, Capability, Language, LanguageRegistry,
    language_settings::LanguageSettings,
    proto::{deserialize_version, serialize_version},
};
use parking_lot::Mutex;
use paths::home_dir;
use pending_op::{PendingOp, PendingOpId, PendingOps, PendingOpsSummary};
use postage::stream::Stream as _;
use rpc::{
    AnyProtoClient, TypedEnvelope,
    proto::{self, git_reset, split_repository_update},
};
use serde::Deserialize;
use settings::{GitDiffBaseSetting, Settings, SettingsLocation, SettingsStore, WorktreeId};
use smallvec::SmallVec;
use smol::future::yield_now;
use std::{
    cell::RefCell,
    cmp::Ordering,
    collections::{BTreeSet, HashSet, VecDeque, hash_map::Entry},
    ffi::{OsStr, OsString},
    future::Future,
    mem,
    ops::Range,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    str::FromStr,
    sync::{
        Arc,
        atomic::{self, AtomicU64},
    },
    time::{Duration, Instant, SystemTime},
};
use sum_tree::{Edit, SumTree, TreeMap};
use task::Shell;
use text::{Bias, BufferId, OffsetRangeExt, Rope, ToOffset};
use util::{
    ResultExt, debug_panic,
    paths::{PathStyle, SanitizedPath},
    post_inc,
    rel_path::RelPath,
};
pub use worktree::is_submodule_git_dir;
use worktree::{
    File, PathChange, PathKey, PathProgress, PathSummary, PathTarget, ProjectEntryId,
    UpdatedGitRepositoriesSet, UpdatedGitRepository, Worktree, WorktreeSettings,
};
use zeroize::Zeroize;

pub struct GitStore {
    state: GitStoreState,
    project: Option<WeakEntity<Project>>,
    buffer_store: Entity<BufferStore>,
    worktree_store: Entity<WorktreeStore>,
    repositories: HashMap<RepositoryId, Entity<Repository>>,
    parked_repositories: Vec<ParkedRepository>,
    diff_base: GitDiffBaseSetting,
    display_diffs: HashMap<RepositoryId, DisplayDiff>,
    worktree_ids: HashMap<RepositoryId, HashSet<WorktreeId>>,
    active_repo_id: Option<RepositoryId>,
    loading_diffs:
        HashMap<(BufferId, DiffKind), Shared<Task<Result<Entity<BufferDiff>, Arc<anyhow::Error>>>>>,
    diffs: HashMap<BufferId, Entity<BufferGitState>>,
    buffer_ids_by_index_text_buffer_id: HashMap<BufferId, BufferId>,
    shared_diffs: HashMap<proto::PeerId, HashMap<BufferId, SharedDiffs>>,
    object_read_limiter: Arc<Semaphore>,
    _subscriptions: Vec<Subscription>,
}

const MIN_PARKED_REPOSITORY_DEPTH: usize = 2;

pub const MAX_CONCURRENT_OBJECT_READS: usize = 16;

/// Git matches every pathspec against every index entry, so the cost of a
/// scoped `git status`/`git diff` grows with the number of paths. On large
/// repositories a scan of the whole repository is cheaper than this many paths.
const MAX_SCOPED_STATUS_PATHS: usize = 64;

#[derive(Clone, Debug)]
pub struct ParkedRepository {
    worktree_id: WorktreeId,
    work_directory_abs_path: Arc<Path>,
    dot_git_abs_path: Arc<Path>,
    repository_dir_abs_path: Arc<Path>,
    common_dir_abs_path: Arc<Path>,
}

impl ParkedRepository {
    #[cfg(feature = "test-support")]
    pub fn work_directory_abs_path(&self) -> &Path {
        &self.work_directory_abs_path
    }
}

#[derive(Default)]
struct DisplayDiff {
    buffers: Option<(Entity<diff_buffer_list::DiffBufferList>, Subscription)>,
    refresh: Option<Task<()>>,
}

#[derive(Default)]
struct SharedDiffs {
    unstaged: Option<Entity<BufferDiff>>,
    uncommitted: Option<Entity<BufferDiff>>,
}

struct BufferGitState {
    unstaged_diff: Option<WeakEntity<BufferDiff>>,
    staged_diff: Option<(WeakEntity<BufferDiff>, Entity<Buffer>)>,
    uncommitted_diff: Option<WeakEntity<BufferDiff>>,
    oid_diffs: HashMap<Option<git::Oid>, WeakEntity<BufferDiff>>,
    conflict_set: Option<WeakEntity<ConflictSet>>,
    recalculate_diff_task: Option<Task<Result<()>>>,
    reparse_conflict_markers_task: Option<Task<Result<()>>>,
    language: Option<Arc<Language>>,
    language_registry: Option<Arc<LanguageRegistry>>,
    conflict_updated_futures: Vec<oneshot::Sender<()>>,
    recalculating_tx: postage::watch::Sender<bool>,

    /// These operation counts are used to ensure that head and index text
    /// values read from the git repository are up-to-date with any hunk staging
    /// operations that have been performed on the BufferDiff.
    ///
    /// The operation count is incremented immediately when the user initiates a
    /// hunk stage/unstage operation. Then, upon finishing writing the new index
    /// text do disk, the `operation count as of write` is updated to reflect
    /// the operation count that prompted the write.
    hunk_staging_operation_count: usize,
    hunk_staging_operation_count_as_of_write: usize,
    /// The newest hunk staging write, with its operation count. An earlier
    /// write the repository skipped for it, or that failed with it still to
    /// run, takes its receipt.
    latest_index_write: Option<(usize, IndexWriteReceipt)>,

    head_text: Option<Arc<str>>,
    index_text: Option<Arc<str>>,
    /// The optimistic, in-flight index state: the sole input to the index write,
    /// expressed relative to the currently-loaded index text (`I0`). Never shown
    /// to any view (views use per-diff pending hunks). Cleared when a
    /// recalculation settles.
    ///
    /// `I0` is immutable for the lifetime of any pending edit (the index text
    /// buffer is only fast-forwarded when a recalculation settles, which clears
    /// this state in the same update), so byte offsets stay valid for the whole
    /// window.
    pending_index_edits: PendingIndexEdits,
    oid_texts: HashMap<git::Oid, Arc<str>>,
    head_text_buffer: WeakEntity<Buffer>,
    index_text_buffer: WeakEntity<Buffer>,
    index_text_buffer_language_enabled: bool,
    head_changed: bool,
    index_changed: bool,
    language_changed: bool,
    file: Option<Arc<dyn language::File>>,
    last_whitespace_diff_mode: WhitespaceDiffMode,
    last_word_diff_enabled: bool,
}

/// Resolves to the edits carried by the index write Git ran in the end: this
/// write's own, or those of a later write whose receipt it took, whether or
/// not that later write did what its own stage or unstage asked. An error
/// means no write ran after this one.
type IndexWriteReceipt = Shared<oneshot::Receiver<Result<PendingIndexEdits, Arc<anyhow::Error>>>>;

/// What a stage or unstage asked the index to hold: its own pending index
/// edits, and the index ranges whose pending edits it cancelled without
/// replacing them, such as re-staging a hunk whose unstage is still pending,
/// which must stay free of edits.
struct RequestedIndexEdits {
    edits: PendingIndexEdits,
    cancelled: Vec<Range<usize>>,
}

/// Replacements of index text ranges, or `None` to remove the file from the
/// index.
type PendingIndexEdits = Option<Vec<(Range<usize>, Arc<str>)>>;

/// Whether `written` still holds what `requested` asked for: every one of its
/// edits, and none touching a range it cancelled. An edit is the same only if
/// it is the same allocation, so an edit replaced by a later one with equal
/// text, such as unstaging and staging a hunk again, does not count.
fn carries_index_edits(written: &PendingIndexEdits, requested: &RequestedIndexEdits) -> bool {
    match (written, &requested.edits) {
        (None, None) => true,
        (Some(written), Some(edits)) => {
            edits.iter().all(|(range, text)| {
                written.iter().any(|(written_range, written_text)| {
                    written_range == range && Arc::ptr_eq(written_text, text)
                })
            }) && written.iter().all(|(written_range, _)| {
                requested
                    .cancelled
                    .iter()
                    .all(|cancelled| !index_ranges_touch(written_range, cancelled))
            })
        }
        _ => false,
    }
}

/// Whether two index ranges overlap or meet, which is when one pending index
/// edit replaces another.
fn index_ranges_touch(a: &Range<usize>, b: &Range<usize>) -> bool {
    !(a.end < b.start || b.end < a.start)
}

fn pending_hunks(
    hunks: &[DiffHunk],
    version: &clock::Global,
    sense: PendingSense,
) -> Vec<PendingHunk> {
    hunks
        .iter()
        .map(|hunk| {
            PendingHunk::new(
                hunk.buffer_range.clone(),
                hunk.diff_base_byte_range.clone(),
                version.clone(),
                sense,
            )
        })
        .collect()
}

fn hunk_selection_matches(
    hunk_offset: &Range<usize>,
    hunk_base_byte_range: &Range<usize>,
    selection_offset: &Range<usize>,
    selection_base_byte_range: &Range<usize>,
    has_exact_hunk_match: bool,
    full_buffer: bool,
) -> bool {
    if full_buffer {
        return true;
    }
    if has_exact_hunk_match {
        return hunk_offset == selection_offset
            && hunk_base_byte_range == selection_base_byte_range;
    }
    if !selection_base_byte_range.is_empty() {
        if selection_offset.is_empty() {
            return hunk_offset.is_empty() && hunk_offset.start == selection_offset.start;
        }
        if hunk_offset.is_empty() {
            return false;
        }
        return hunk_offset.start < selection_offset.end
            && selection_offset.start < hunk_offset.end;
    }
    if hunk_offset.is_empty() && selection_offset.is_empty() {
        hunk_offset.start == selection_offset.start
    } else if selection_offset.is_empty() {
        hunk_offset.start < selection_offset.start && selection_offset.start < hunk_offset.end
    } else if hunk_offset.is_empty() {
        selection_offset.start < hunk_offset.start && hunk_offset.start < selection_offset.end
    } else {
        hunk_offset.start < selection_offset.end && selection_offset.start < hunk_offset.end
    }
}

fn selection_has_exact_hunk_match(
    snapshot: &buffer_diff::BufferDiffSnapshot,
    selection: &DiffHunkSelection,
    selection_offset: &Range<usize>,
    buffer_snapshot: &text::BufferSnapshot,
) -> bool {
    snapshot
        .raw_hunks_intersecting_range_for_whitespace_filter(
            selection.buffer_range.clone(),
            buffer_snapshot,
            selection.whitespace_diff_filter,
        )
        .any(|hunk| {
            hunk.buffer_range.to_offset(buffer_snapshot) == *selection_offset
                && hunk.diff_base_byte_range == selection.diff_base_byte_range
        })
}

struct DiffBaseLoad {
    buffer_id: BufferId,
    repo_path: RepoPath,
    kind: DiffBaseLoadKind,
}

enum DiffBaseLoadKind {
    /// HEAD and index text.
    Committed(oneshot::Sender<Result<DiffBasesChange>>),
    /// Index text.
    Staged(oneshot::Sender<Result<Option<String>>>),
}

impl DiffBaseLoad {
    fn revisions(&self) -> Vec<String> {
        let path = self.repo_path.as_unix_str();
        match self.kind {
            DiffBaseLoadKind::Committed(_) => vec![format!("HEAD:{path}"), format!(":{path}")],
            DiffBaseLoadKind::Staged(_) => vec![format!(":{path}")],
        }
    }

    /// Sends this load's result, given the result of loading its `revisions`.
    fn finish(self, texts: Result<Vec<Option<Vec<u8>>>>) {
        match self.kind {
            DiffBaseLoadKind::Committed(result_tx) => {
                let result = texts.and_then(|texts| {
                    let mut texts = texts.into_iter();
                    let head = texts.next().flatten().map(decode_git_text).transpose()?;
                    let index = texts.next().flatten().map(decode_git_text).transpose()?;
                    Ok(if head == index {
                        DiffBasesChange::SetBoth(head)
                    } else {
                        DiffBasesChange::SetEach { index, head }
                    })
                });
                result_tx.send(result).ok();
            }
            // Like `GitRepository::load_index_text`, treats an unreadable index entry as a
            // missing one, so the unstaged diff still opens.
            DiffBaseLoadKind::Staged(result_tx) => {
                let index = texts
                    .context("failed to load index text")
                    .warn_on_err()
                    .and_then(|texts| texts.into_iter().next().flatten());
                result_tx.send(index.map(decode_git_text).transpose()).ok();
            }
        }
    }
}

/// Loads all groups' revisions with one `git cat-file` process. One unreadable revision fails the
/// whole batch, so after a failure each group is retried in its own process.
async fn load_revision_groups(
    backend: &dyn GitRepository,
    mut groups: Vec<Vec<String>>,
) -> Vec<Result<Vec<Option<Vec<u8>>>>> {
    // `git cat-file --batch` reads one revision per line, so `load_revisions` fails any batch with
    // a newline in a revision. Loading those groups on their own keeps them from sending every
    // other group to the retries below.
    let separate_groups = groups
        .iter_mut()
        .enumerate()
        .filter(|(_, group)| group.iter().any(|revision| revision.contains('\n')))
        .map(|(index, group)| (index, mem::take(group)))
        .collect::<Vec<_>>();
    let mut results = match backend.load_revisions(groups.concat()).await {
        Ok(texts) => {
            let mut texts = texts.into_iter();
            groups
                .iter()
                .map(|group| Ok(texts.by_ref().take(group.len()).collect()))
                .collect()
        }
        Err(error) if groups.len() == 1 => vec![Err(error)],
        Err(error) => {
            log::warn!(
                "retrying {} revision groups separately: {error:#}",
                groups.len()
            );
            let mut results = Vec::with_capacity(groups.len());
            for group in groups {
                results.push(backend.load_revisions(group).await);
            }
            results
        }
    };
    for (index, group) in separate_groups {
        if let Some(result) = results.get_mut(index) {
            *result = backend.load_revisions(group).await;
        }
    }
    results
}

async fn load_diff_bases(state: RepositoryState, loads: Vec<DiffBaseLoad>, cx: AsyncApp) {
    match state {
        RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
            // A batch can hold many texts, so decode them off the main thread.
            cx.background_spawn(async move {
                let groups = loads.iter().map(DiffBaseLoad::revisions).collect();
                let results = load_revision_groups(backend.as_ref(), groups).await;
                for (load, texts) in loads.into_iter().zip(results) {
                    load.finish(texts);
                }
            })
            .await;
        }
        RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
            use proto::open_uncommitted_diff_response::Mode;

            let project_id = project_id.to_proto();
            for load in loads {
                let buffer_id = load.buffer_id.to_proto();
                match load.kind {
                    DiffBaseLoadKind::Committed(result_tx) => {
                        let result = async {
                            let response = client
                                .request(proto::OpenUncommittedDiff {
                                    project_id,
                                    buffer_id,
                                })
                                .await?;
                            let mode =
                                Mode::try_from(response.mode).ok().context("Invalid mode")?;
                            Ok(match mode {
                                Mode::IndexMatchesHead => {
                                    DiffBasesChange::SetBoth(response.committed_text)
                                }
                                Mode::IndexAndHead => DiffBasesChange::SetEach {
                                    head: response.committed_text,
                                    index: response.staged_text,
                                },
                            })
                        }
                        .await;
                        result_tx.send(result).ok();
                    }
                    DiffBaseLoadKind::Staged(result_tx) => {
                        let result = client
                            .request(proto::OpenUnstagedDiff {
                                project_id,
                                buffer_id,
                            })
                            .await
                            .map(|response| response.staged_text);
                        result_tx.send(result).ok();
                    }
                }
            }
        }
    }
}

fn decode_git_text(bytes: Vec<u8>) -> Result<String> {
    let text = decode_text(bytes)?.text;
    anyhow::ensure!(
        !is_binary_content(text.as_bytes()),
        "Binary files are not supported"
    );
    Ok(text)
}

#[derive(Debug)]
pub struct CommitDiff {
    pub files: Vec<CommitFile>,
    pub is_shallow_boundary: bool,
}

#[derive(Debug)]
pub struct CommitFile {
    pub path: RepoPath,
    pub old_text: Option<String>,
    pub new_text: Option<String>,
    pub is_binary: bool,
}

impl CommitFile {
    pub fn status(&self) -> CommitFileStatus {
        match (&self.old_text, &self.new_text) {
            (None, Some(_)) => CommitFileStatus::Added,
            (Some(_), None) => CommitFileStatus::Deleted,
            _ => CommitFileStatus::Modified,
        }
    }
}

fn decode_commit_diff(diff: git::repository::CommitDiff) -> CommitDiff {
    let files = diff
        .files
        .into_iter()
        .map(|file| {
            let git::repository::CommitFile {
                path,
                old_content,
                new_content,
                mut is_binary,
            } = file;

            if is_binary {
                return CommitFile {
                    path,
                    old_text: old_content.map(|_| String::new()),
                    new_text: new_content.map(|_| String::new()),
                    is_binary,
                };
            }

            let mut decode_content = |content: Option<Vec<u8>>| {
                content.map(|content| match decode_git_text(content) {
                    Ok(text) => text,
                    Err(error) => {
                        log::debug!(
                            "treating commit content for {} as binary after decoding failed: {error:#}",
                            path.as_unix_str()
                        );
                        is_binary = true;
                        String::new()
                    }
                })
            };
            let mut old_text = decode_content(old_content);
            let mut new_text = decode_content(new_content);
            if is_binary {
                old_text = old_text.map(|_| String::new());
                new_text = new_text.map(|_| String::new());
            }

            CommitFile {
                path,
                old_text,
                new_text,
                is_binary,
            }
        })
        .collect();
    CommitDiff {
        files,
        is_shallow_boundary: diff.is_shallow_boundary,
    }
}

#[derive(Clone, Debug)]
enum DiffBasesChange {
    SetIndex(Option<String>),
    SetHead(Option<String>),
    SetEach {
        index: Option<String>,
        head: Option<String>,
    },
    SetBoth(Option<String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DiffKind {
    Unstaged,
    Staged,
    Uncommitted,
    SinceOid(Option<git::Oid>),
}

struct GitDiffOperations {
    project: WeakEntity<Project>,
    kind: DiffKind,
}

impl DiffOperations for GitDiffOperations {
    fn supports_staging(&self) -> bool {
        matches!(self.kind, DiffKind::Unstaged | DiffKind::Uncommitted)
    }

    fn supports_unstaging(&self) -> bool {
        matches!(self.kind, DiffKind::Staged | DiffKind::Uncommitted)
    }

    fn supports_restore(&self) -> bool {
        matches!(self.kind, DiffKind::Unstaged | DiffKind::Uncommitted)
    }

    fn stage(
        &self,
        diff: Entity<BufferDiff>,
        buffer: Option<Entity<Buffer>>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        self.project
            .update(cx, |project, cx| {
                anyhow::Ok(match self.kind {
                    DiffKind::Unstaged => {
                        let buffer = buffer.context("unstaged diff has no worktree buffer")?;
                        project.stage_hunk_selections(buffer, diff, hunk_selections, cx)
                    }
                    DiffKind::Uncommitted => {
                        let buffer = buffer.context("uncommitted diff has no worktree buffer")?;
                        let secondary_diff = diff
                            .read(cx)
                            .secondary_diff()
                            .context("diff has no unstaged secondary")?;
                        project.stage_hunk_selections(buffer, secondary_diff, hunk_selections, cx)
                    }
                    _ => Task::ready(Ok(())),
                })
            })
            .and_then(|result| result)
            .unwrap_or_else(|error| Task::ready(Err(error)))
    }

    fn unstage(
        &self,
        diff: Entity<BufferDiff>,
        buffer: Option<Entity<Buffer>>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut App,
    ) -> Task<Result<()>> {
        self.project
            .update(cx, |project, cx| {
                anyhow::Ok(match self.kind {
                    DiffKind::Staged => {
                        project.unstage_staged_hunk_selections(diff, hunk_selections, cx)
                    }
                    DiffKind::Uncommitted => {
                        let buffer = buffer.context("uncommitted diff has no worktree buffer")?;
                        project.unstage_uncommitted_hunk_selections(
                            buffer,
                            diff,
                            hunk_selections,
                            cx,
                        )
                    }
                    _ => Task::ready(Ok(())),
                })
            })
            .and_then(|result| result)
            .unwrap_or_else(|error| Task::ready(Err(error)))
    }
}

struct IndexTextFile {
    path: Arc<RelPath>,
    full_path: PathBuf,
    path_style: PathStyle,
    file_name: String,
    worktree_id: WorktreeId,
    is_private: bool,
}

impl IndexTextFile {
    fn new(file: &dyn language::File, cx: &App) -> Self {
        Self {
            path: file.path().clone(),
            full_path: file.full_path(cx),
            path_style: file.path_style(cx),
            file_name: file.file_name(cx).to_string(),
            worktree_id: file.worktree_id(cx),
            is_private: file.is_private(),
        }
    }
}

impl language::File for IndexTextFile {
    fn as_local(&self) -> Option<&dyn language::LocalFile> {
        None
    }

    fn disk_state(&self) -> language::DiskState {
        language::DiskState::Historic { was_deleted: false }
    }

    fn path(&self) -> &Arc<RelPath> {
        &self.path
    }

    fn full_path(&self, _: &App) -> PathBuf {
        self.full_path.clone()
    }

    fn path_style(&self, _: &App) -> PathStyle {
        self.path_style
    }

    fn file_name<'a>(&'a self, _: &'a App) -> &'a str {
        &self.file_name
    }

    fn worktree_id(&self, _: &App) -> WorktreeId {
        self.worktree_id
    }

    fn to_proto(&self, _: &App) -> rpc::proto::File {
        rpc::proto::File {
            worktree_id: self.worktree_id.to_proto(),
            entry_id: None,
            path: self.path.as_ref().as_unix_str().to_owned(),
            mtime: None,
            is_deleted: false,
            is_historic: true,
            is_private: self.is_private,
        }
    }

    fn is_private(&self) -> bool {
        self.is_private
    }
}

struct GlobalGitConfigWritten;

impl Global for GlobalGitConfigWritten {}

enum GitStoreState {
    Local {
        next_repository_id: Arc<AtomicU64>,
        downstream: Option<LocalDownstreamState>,
        project_environment: Entity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        _fs_watches: Box<[Task<()>]>,
    },
    Remote {
        upstream_client: AnyProtoClient,
        upstream_project_id: u64,
        downstream: Option<(AnyProtoClient, ProjectId)>,
    },
}

enum DownstreamUpdate {
    UpdateRepository(RepositorySnapshot),
    RemoveRepository(RepositoryId),
}

struct LocalDownstreamState {
    client: AnyProtoClient,
    project_id: ProjectId,
    updates_tx: mpsc::UnboundedSender<DownstreamUpdate>,
    _task: Task<Result<()>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusEntry {
    pub repo_path: RepoPath,
    pub status: FileStatus,
    pub diff_stat: Option<DiffStat>,
    pub staged_diff_stat: Option<DiffStat>,
    pub unstaged_diff_stat: Option<DiffStat>,
}

impl StatusEntry {
    fn to_proto(&self) -> proto::StatusEntry {
        let simple_status = match self.status {
            FileStatus::Ignored | FileStatus::Untracked => proto::GitStatus::Added as i32,
            FileStatus::Unmerged { .. } => proto::GitStatus::Conflict as i32,
            FileStatus::Tracked(TrackedStatus {
                index_status,
                worktree_status,
            }) => tracked_status_to_proto(if worktree_status != StatusCode::Unmodified {
                worktree_status
            } else {
                index_status
            }),
        };

        proto::StatusEntry {
            repo_path: self.repo_path.as_unix_str().to_owned(),
            simple_status,
            status: Some(status_to_proto(self.status)),
            diff_stat_added: self.diff_stat.map(|ds| ds.added),
            diff_stat_deleted: self.diff_stat.map(|ds| ds.deleted),
            staged_diff_stat_added: self.staged_diff_stat.map(|ds| ds.added),
            staged_diff_stat_deleted: self.staged_diff_stat.map(|ds| ds.deleted),
            unstaged_diff_stat_added: self.unstaged_diff_stat.map(|ds| ds.added),
            unstaged_diff_stat_deleted: self.unstaged_diff_stat.map(|ds| ds.deleted),
        }
    }
}

impl TryFrom<proto::StatusEntry> for StatusEntry {
    type Error = anyhow::Error;

    fn try_from(value: proto::StatusEntry) -> Result<Self, Self::Error> {
        let repo_path = RepoPath::from_proto(&value.repo_path).context("invalid repo path")?;
        let status = status_from_proto(value.simple_status, value.status)?;
        let diff_stat = match (value.diff_stat_added, value.diff_stat_deleted) {
            (Some(added), Some(deleted)) => Some(DiffStat { added, deleted }),
            _ => None,
        };
        let staged_diff_stat = match (value.staged_diff_stat_added, value.staged_diff_stat_deleted)
        {
            (Some(added), Some(deleted)) => Some(DiffStat { added, deleted }),
            _ => None,
        };
        let unstaged_diff_stat = match (
            value.unstaged_diff_stat_added,
            value.unstaged_diff_stat_deleted,
        ) {
            (Some(added), Some(deleted)) => Some(DiffStat { added, deleted }),
            _ => None,
        };
        Ok(Self {
            repo_path,
            status,
            diff_stat,
            staged_diff_stat,
            unstaged_diff_stat,
        })
    }
}

impl sum_tree::Item for StatusEntry {
    type Summary = PathSummary<GitSummary>;

    fn summary(&self, _: <Self::Summary as sum_tree::Summary>::Context<'_>) -> Self::Summary {
        PathSummary {
            max_path: self.repo_path.as_ref().clone(),
            item_summary: self.status.summary(),
        }
    }
}

impl sum_tree::KeyedItem for StatusEntry {
    type Key = PathKey;

    fn key(&self) -> Self::Key {
        PathKey(self.repo_path.as_ref().clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepositoryId(pub u64);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeDetails {
    pub merge_heads_by_conflicted_path: TreeMap<RepoPath, Vec<Option<SharedString>>>,
    pub message: Option<SharedString>,
}

#[derive(Clone)]
pub enum CommitDataState {
    Loading(Option<Shared<oneshot::Receiver<Arc<CommitData>>>>),
    Loaded(Arc<CommitData>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepositorySnapshot {
    pub id: RepositoryId,
    pub statuses_by_path: SumTree<StatusEntry>,
    pub work_directory_abs_path: Arc<Path>,
    pub dot_git_abs_path: Arc<Path>,
    /// Absolute path to the directory holding this worktree's Git state.
    ///
    /// For a linked worktree this is the worktree-specific directory under the
    /// common Git directory, such as `<main>/.git/worktrees/<name>`.
    pub repository_dir_abs_path: Arc<Path>,
    /// Absolute path to the repository's common Git directory.
    ///
    /// For a normal checkout this is `<work_directory>/.git`. For a linked
    /// worktree this is the common Git directory shared by all worktrees. If
    /// that common directory is a bare repository, there may be no main
    /// worktree path to derive from it.
    pub common_dir_abs_path: Arc<Path>,
    pub path_style: PathStyle,
    pub branch: Option<Branch>,
    pub branch_list: Arc<[Branch]>,
    pub branch_list_error: Option<SharedString>,
    pub remote_default_branch: Option<SharedString>,
    pub head_commit: Option<CommitDetails>,
    pub scan_id: u64,
    pub merge: MergeDetails,
    pub remote_origin_url: Option<String>,
    pub remote_upstream_url: Option<String>,
    pub stash_entries: GitStash,
    pub linked_worktrees: Arc<[GitWorktree]>,
}

type JobId = u64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobInfo {
    pub start: Instant,
    pub message: SharedString,
}

struct CommitDataHandler {
    _task: Task<()>,
    commit_data_request: async_channel::Sender<Oid>,
    completion_senders: HashMap<Oid, oneshot::Sender<Arc<CommitData>>>,
    pending_requests: HashSet<Oid>,
}

/// Represents the handler of a git cat-file --batch process within Zed
/// It's used to lazily fetch commit data as needed (whatever a user is viewing)
enum CommitDataHandlerState {
    /// The handler is open and processing requests
    Open(CommitDataHandler),
    /// The handler closed because it didn't receive any requests in the last 10s
    /// or hasn't been open before
    Closed,
}

enum NextCommitDataRequest {
    Request(BoxFuture<'static, Result<proto::GetCommitDataResponse>>),
    Idle,
    Closed,
}

pub struct InitialGitGraphData {
    fetch_task: Task<()>,
    pub error: Option<SharedString>,
    pub commit_data: Vec<Arc<InitialGraphCommitData>>,
    pub commit_oid_to_index: HashMap<Oid, usize>,
    subscribers: Vec<async_channel::Sender<Result<Vec<Arc<InitialGraphCommitData>>, SharedString>>>,
}

pub struct GraphDataResponse<'a> {
    pub commits: &'a [Arc<InitialGraphCommitData>],
    pub is_loading: bool,
    pub error: Option<SharedString>,
}

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum UnshallowState {
    #[default]
    Idle,
    InProgress,
    Unshallowed,
}

pub struct Repository {
    this: WeakEntity<Self>,
    snapshot: RepositorySnapshot,
    unshallow_state: UnshallowState,
    commit_message_buffer: Option<Entity<Buffer>>,
    git_store: WeakEntity<GitStore>,
    object_read_limiter: Arc<Semaphore>,
    // For a local repository, holds paths that have had worktree events since the last status scan completed,
    // and that should be examined during the next status scan.
    paths_needing_status_update: Vec<Vec<RepoPath>>,
    job_sender: mpsc::UnboundedSender<GitJob>,
    _worker_task: Task<()>,
    active_jobs: HashMap<JobId, JobInfo>,
    job_debug_queue: job_debug_queue::GitJobDebugQueue,
    pending_ops: SumTree<PendingOps>,
    job_id: JobId,
    // The most recent diff base load job's loads, and `job_id` just after that job was queued.
    pending_diff_base_loads: (JobId, Weak<RefCell<Vec<DiffBaseLoad>>>),
    askpass_delegates: RemoteAskPassDelegates,
    latest_askpass_id: u64,
    repository_state: Shared<Task<Result<RepositoryState, String>>>,
    initial_graph_data: HashMap<(LogSource, LogOrder), InitialGitGraphData>,
    commit_data_handler: CommitDataHandlerState,
    commit_data: HashMap<Oid, CommitDataState>,
    auto_fetch: AutoFetchState,
}

struct AutoFetchState {
    enabled: bool,
    interval_secs: u64,
    task: Option<Task<()>>,
}

impl Default for AutoFetchState {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: 60,
            task: None,
        }
    }
}

type RemoteAskPassDelegates = Arc<Mutex<HashMap<u64, RemoteAskPassDelegate>>>;

struct RemoteAskPassDelegate {
    delegate: AskPassDelegate,
    active_request_cancellation: Option<oneshot::Sender<()>>,
}

struct RemoteAskPassOperation {
    askpass_id: u64,
    delegates: RemoteAskPassDelegates,
}

impl RemoteAskPassOperation {
    fn new(askpass_id: u64, delegate: AskPassDelegate, delegates: RemoteAskPassDelegates) -> Self {
        let previous = delegates.lock().insert(
            askpass_id,
            RemoteAskPassDelegate {
                delegate,
                active_request_cancellation: None,
            },
        );
        debug_assert!(previous.is_none());
        Self {
            askpass_id,
            delegates,
        }
    }
}

impl Drop for RemoteAskPassOperation {
    fn drop(&mut self) {
        let delegate = self.delegates.lock().remove(&self.askpass_id);
        debug_assert!(delegate.is_some());
    }
}

impl std::ops::Deref for Repository {
    type Target = RepositorySnapshot;

    fn deref(&self) -> &Self::Target {
        &self.snapshot
    }
}

#[derive(Clone)]
pub struct LocalRepositoryState {
    pub fs: Arc<dyn Fs>,
    pub backend: Arc<dyn GitRepository>,
    pub environment: Arc<HashMap<String, String>>,
}

impl LocalRepositoryState {
    async fn new(
        work_directory_abs_path: Arc<Path>,
        dot_git_abs_path: Arc<Path>,
        project_environment: WeakEntity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        is_trusted: bool,
        cx: &mut AsyncApp,
    ) -> anyhow::Result<Self> {
        let environment = project_environment
                .update(cx, |project_environment, cx| {
                    project_environment.local_directory_environment(&Shell::System, work_directory_abs_path.clone(), cx)
                })?
                .await
                .unwrap_or_else(|| {
                    log::error!("failed to get working directory environment for repository {work_directory_abs_path:?}");
                    HashMap::default()
                });
        let search_paths = environment.get("PATH").map(|val| val.to_owned());
        let backend = cx
            .background_spawn({
                let fs = fs.clone();
                async move {
                    let system_git_binary_path = search_paths
                        .and_then(|search_paths| {
                            which::which_in("git", Some(search_paths), &work_directory_abs_path)
                                .ok()
                        })
                        .or_else(|| which::which("git").ok());
                    fs.open_repo(&dot_git_abs_path, system_git_binary_path.as_deref())
                        .with_context(|| format!("opening repository at {dot_git_abs_path:?}"))
                }
            })
            .await?;
        backend.set_trusted(is_trusted);
        Ok(LocalRepositoryState {
            backend,
            environment: Arc::new(environment),
            fs,
        })
    }
}

#[derive(Clone)]
pub struct RemoteRepositoryState {
    pub project_id: ProjectId,
    pub client: AnyProtoClient,
}

#[derive(Clone)]
pub enum RepositoryState {
    Local(LocalRepositoryState),
    Remote(RemoteRepositoryState),
}

enum PermalinkTarget {
    Buffer {
        buffer_id: BufferId,
        selection: Range<u32>,
    },
    File(ProjectPath),
}

impl PermalinkTarget {
    fn selection(&self) -> Option<Range<u32>> {
        match self {
            Self::Buffer { selection, .. } => Some(selection.clone()),
            Self::File(_) => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitGraphEvent {
    CountUpdated(usize),
    FullyLoaded,
    LoadingError,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepositoryEvent {
    StatusesChanged,
    HeadChanged,
    BranchListChanged,
    TagsChanged,
    StashEntriesChanged,
    GitWorktreeListChanged,
    PendingOpsChanged { pending_ops: SumTree<PendingOps> },
    GraphEvent((LogSource, LogOrder), GitGraphEvent),
}

#[derive(Clone, Debug)]
pub struct JobsUpdated;

#[derive(Debug)]
pub enum GitStoreEvent {
    ActiveRepositoryChanged(Option<RepositoryId>),
    /// Bool is true when the repository that's updated is the active repository
    RepositoryUpdated(RepositoryId, RepositoryEvent, bool),
    RepositoryAdded,
    RepositoryRemoved(RepositoryId),
    IndexWriteError(anyhow::Error),
    JobsUpdated,
    ConflictsUpdated,
    GlobalConfigurationUpdated,
    DiffBaseChanged(Option<RepositoryId>),
}

impl EventEmitter<RepositoryEvent> for Repository {}
impl EventEmitter<JobsUpdated> for Repository {}
impl EventEmitter<GitStoreEvent> for GitStore {}

pub struct GitJob {
    id: JobId,
    job: Box<dyn FnOnce(RepositoryState, &mut AsyncApp) -> Task<()>>,
    key: Option<GitJobKey>,
}

#[derive(PartialEq, Eq)]
enum GitJobKey {
    WriteIndex(Vec<RepoPath>),
    ReloadBufferDiffBases,
    RefreshStatuses,
    ReloadGitState,
}

impl GitStore {
    pub fn local(
        worktree_store: &Entity<WorktreeStore>,
        buffer_store: Entity<BufferStore>,
        environment: Entity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) -> Self {
        let _fs_watches = if fs.is_fake() {
            Box::new([])
        } else {
            [
                git_xdg_config_path(std::env::var_os("XDG_CONFIG_HOME")),
                home_dir().join(".gitconfig"),
            ]
            .into_iter()
            .map(|path| {
                let fs = fs.clone();

                cx.spawn(async move |this, cx| {
                    let watcher = fs.watch(&path, Duration::from_millis(100));
                    let (mut watcher, _) = watcher.await;
                    while let Some(_) = watcher.next().await {
                        let Ok(_) = this.update(cx, |this, cx| {
                            let GitStoreState::Local {
                                project_environment,
                                fs,
                                ..
                            } = &this.state
                            else {
                                return;
                            };
                            let project_environment = project_environment.downgrade();
                            let fs = fs.clone();
                            let repositories_to_respawn = this
                                .repositories
                                .iter()
                                .filter_map(|(repository_id, repo)| {
                                    repo.read(cx)
                                        .job_sender
                                        .is_closed()
                                        .then_some((*repository_id, repo.clone()))
                                })
                                .collect::<Vec<_>>();
                            for (repository_id, repo) in repositories_to_respawn {
                                let is_trusted = this.repository_is_trusted(repository_id, cx);
                                repo.update(cx, |repo, cx| {
                                    repo.respawn_local_worker(
                                        project_environment.clone(),
                                        fs.clone(),
                                        is_trusted,
                                        cx,
                                    );
                                    repo.schedule_scan(None, cx);
                                })
                            }
                            let display_repo_ids =
                                this.display_diffs.keys().copied().collect::<Vec<_>>();
                            for repository_id in display_repo_ids {
                                this.refresh_diff_base_for_repo(repository_id, cx);
                            }
                            cx.emit(GitStoreEvent::GlobalConfigurationUpdated);
                        }) else {
                            return;
                        };
                    }
                })
            })
            .collect::<Vec<_>>()
            .into_boxed_slice()
        };

        Self::new(
            worktree_store.clone(),
            buffer_store,
            GitStoreState::Local {
                next_repository_id: Arc::new(AtomicU64::new(1)),
                downstream: None,
                project_environment: environment,
                _fs_watches,
                fs,
            },
            cx,
        )
    }

    pub fn remote(
        worktree_store: &Entity<WorktreeStore>,
        buffer_store: Entity<BufferStore>,
        upstream_client: AnyProtoClient,
        project_id: u64,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(
            worktree_store.clone(),
            buffer_store,
            GitStoreState::Remote {
                upstream_client,
                upstream_project_id: project_id,
                downstream: None,
            },
            cx,
        )
    }

    fn new(
        worktree_store: Entity<WorktreeStore>,
        buffer_store: Entity<BufferStore>,
        state: GitStoreState,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut _subscriptions = vec![
            cx.subscribe(&worktree_store, Self::on_worktree_store_event),
            cx.subscribe(&buffer_store, Self::on_buffer_store_event),
        ];

        if let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) {
            _subscriptions.push(cx.subscribe(&trusted_worktrees, Self::on_trusted_worktrees_event));
        }

        _subscriptions.push(cx.observe_global::<SettingsStore>(|this, cx| {
            let setting = ProjectSettings::get_global(cx).git.diff_base;
            this.set_diff_base(setting, cx);
            this.activate_parked_repositories_where_parking_disabled(cx);
            this.recalculate_diffs_on_settings_change(cx);
        }));
        _subscriptions.push(
            cx.observe_global::<GlobalGitConfigWritten>(|git_store, cx| {
                git_store.rescan_repositories(cx)
            }),
        );

        let diff_base_setting = ProjectSettings::get_global(cx).git.diff_base;
        GitStore {
            state,
            project: None,
            buffer_store,
            worktree_store,
            repositories: HashMap::default(),
            parked_repositories: Vec::new(),
            diff_base: diff_base_setting,
            display_diffs: HashMap::default(),
            worktree_ids: HashMap::default(),
            active_repo_id: None,
            _subscriptions,
            loading_diffs: HashMap::default(),
            shared_diffs: HashMap::default(),
            object_read_limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_OBJECT_READS)),
            diffs: HashMap::default(),
            buffer_ids_by_index_text_buffer_id: HashMap::default(),
        }
    }

    pub(crate) fn set_project(&mut self, project: WeakEntity<Project>) {
        self.project = Some(project);
    }

    pub fn init(client: &AnyProtoClient) {
        client.add_entity_request_handler(Self::handle_get_remotes);
        client.add_entity_request_handler(Self::handle_get_branches);
        client.add_entity_request_handler(Self::handle_get_default_branch);
        client.add_entity_request_handler(Self::handle_change_branch);
        client.add_entity_request_handler(Self::handle_create_branch);
        client.add_entity_request_handler(Self::handle_rename_branch);
        client.add_entity_request_handler(Self::handle_create_remote);
        client.add_entity_request_handler(Self::handle_remove_remote);
        client.add_entity_request_handler(Self::handle_delete_branch);
        client.add_entity_request_handler(Self::handle_git_init);
        client.add_entity_request_handler(Self::handle_push);
        client.add_entity_request_handler(Self::handle_pull);
        client.add_entity_request_handler(Self::handle_fetch);
        client.add_entity_request_handler(Self::handle_stage);
        client.add_entity_request_handler(Self::handle_unstage);
        client.add_entity_request_handler(Self::handle_stash);
        client.add_entity_request_handler(Self::handle_stash_pop);
        client.add_entity_request_handler(Self::handle_stash_apply);
        client.add_entity_request_handler(Self::handle_stash_drop);
        client.add_entity_request_handler(Self::handle_commit);
        client.add_entity_request_handler(Self::handle_run_hook);
        client.add_entity_request_handler(Self::handle_reset);
        client.add_entity_request_handler(Self::handle_show);
        client.add_entity_request_handler(Self::handle_create_archive_checkpoint);
        client.add_entity_request_handler(Self::handle_restore_archive_checkpoint);
        client.add_entity_request_handler(Self::handle_load_commit_diff);
        client.add_entity_request_handler(Self::handle_checkout_files);
        client.add_entity_request_handler(Self::handle_add_path_to_gitignore);
        client.add_entity_request_handler(Self::handle_add_path_to_git_info_exclude);
        client.add_entity_request_handler(Self::handle_open_commit_message_buffer);
        client.add_entity_request_handler(Self::handle_set_index_text);
        client.add_entity_request_handler(Self::handle_askpass);
        client.add_entity_request_handler(Self::handle_check_for_pushed_commits);
        client.add_entity_request_handler(Self::handle_git_diff);
        client.add_entity_request_handler(Self::handle_tree_diff);
        client.add_entity_request_handler(Self::handle_get_blob_content);
        client.add_entity_request_handler(Self::handle_load_commit_template);
        client.add_entity_request_handler(Self::handle_open_unstaged_diff);
        client.add_entity_request_handler(Self::handle_open_uncommitted_diff);
        client.add_entity_message_handler(Self::handle_update_diff_bases);
        client.add_entity_request_handler(Self::handle_get_file_permalink);
        client.add_entity_request_handler(Self::handle_get_permalink_to_line);
        client.add_entity_request_handler(Self::handle_blame_buffer);
        client.add_entity_request_handler(Self::handle_blame_buffer_at_revision);
        client.add_entity_message_handler(Self::handle_update_repository);
        client.add_entity_message_handler(Self::handle_remove_repository);
        client.add_entity_request_handler(Self::handle_git_clone);
        client.add_entity_request_handler(Self::handle_get_worktrees);
        client.add_entity_request_handler(Self::handle_create_worktree);
        client.add_entity_request_handler(Self::handle_remove_worktree);
        client.add_entity_request_handler(Self::handle_rename_worktree);
        client.add_entity_request_handler(Self::handle_worktree_created_at);
        client.add_entity_request_handler(Self::handle_get_head_sha);
        client.add_entity_request_handler(Self::handle_edit_ref);
        client.add_entity_request_handler(Self::handle_repair_worktrees);
        client.add_entity_request_handler(Self::handle_get_commit_data);
        client.add_entity_stream_request_handler(Self::handle_get_initial_graph_data);
        client.add_entity_stream_request_handler(Self::handle_search_commits);
    }

    pub fn is_local(&self) -> bool {
        matches!(self.state, GitStoreState::Local { .. })
    }

    pub fn rescan_after_global_config_write(cx: &mut App) {
        cx.set_global(GlobalGitConfigWritten);
    }

    fn rescan_repositories(&mut self, cx: &mut Context<Self>) {
        let GitStoreState::Local { downstream, .. } = &self.state else {
            return;
        };
        let updates_tx = downstream
            .as_ref()
            .map(|downstream| downstream.updates_tx.clone());
        for repository in self.repositories.values() {
            repository.update(cx, |repository, cx| {
                repository.schedule_scan(updates_tx.clone(), cx);
            });
        }
        cx.emit(GitStoreEvent::GlobalConfigurationUpdated);
    }

    fn set_active_repo_id(&mut self, repo_id: RepositoryId, cx: &mut Context<Self>) {
        if self.active_repo_id != Some(repo_id) {
            self.active_repo_id = Some(repo_id);
            cx.emit(GitStoreEvent::ActiveRepositoryChanged(Some(repo_id)));
        }
    }

    pub fn set_active_repo_for_path(&mut self, project_path: &ProjectPath, cx: &mut Context<Self>) {
        if let Some((repo, _)) = self.repository_and_path_for_project_path(project_path, cx) {
            self.set_active_repo_id(repo.read(cx).id, cx);
        }
    }

    pub fn set_active_repo_for_worktree(
        &mut self,
        worktree_id: WorktreeId,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self
            .worktree_store
            .read(cx)
            .worktree_for_id(worktree_id, cx)
        else {
            return;
        };
        let worktree_abs_path = worktree.read(cx).abs_path();
        let Some(repo_id) = self
            .repositories
            .values()
            .filter(|repo| {
                let repo_path = &repo.read(cx).work_directory_abs_path;
                // The folder opened in Zed isn't necessarily the repo root; it may be
                // a subdirectory of it, e.g. opening `~/code/myrepo/backend` when the
                // repo lives at `~/code/myrepo`. So match any repo whose work directory
                // contains the folder. Nested repos can produce multiple matches, e.g.
                // opening `~/code/myrepo/vendor/lib` where `vendor/lib` is a submodule
                // matches both `myrepo` and the submodule; `max_by_key` then picks the
                // innermost match (the submodule), which the folder actually belongs to.
                worktree_abs_path.starts_with(repo_path.as_ref())
            })
            .max_by_key(|repo| repo.read(cx).work_directory_abs_path.as_os_str().len())
            .map(|repo| repo.read(cx).id)
        else {
            return;
        };

        self.set_active_repo_id(repo_id, cx);
    }

    pub fn shared(&mut self, project_id: u64, client: AnyProtoClient, cx: &mut Context<Self>) {
        match &mut self.state {
            GitStoreState::Remote {
                downstream: downstream_client,
                ..
            } => {
                for repo in self.repositories.values() {
                    let update = repo.read(cx).snapshot.initial_update(project_id);
                    for update in split_repository_update(update) {
                        client.send(update).log_err();
                    }
                }
                *downstream_client = Some((client, ProjectId(project_id)));
            }
            GitStoreState::Local {
                downstream: downstream_client,
                ..
            } => {
                let mut snapshots = HashMap::default();
                let (updates_tx, mut updates_rx) = mpsc::unbounded();
                for repo in self.repositories.values() {
                    updates_tx
                        .unbounded_send(DownstreamUpdate::UpdateRepository(
                            repo.read(cx).snapshot.clone(),
                        ))
                        .ok();
                }
                *downstream_client = Some(LocalDownstreamState {
                    client: client.clone(),
                    project_id: ProjectId(project_id),
                    updates_tx,
                    _task: cx.spawn(async move |this, cx| {
                        cx.background_spawn(async move {
                            while let Some(update) = updates_rx.next().await {
                                match update {
                                    DownstreamUpdate::UpdateRepository(snapshot) => {
                                        if let Some(old_snapshot) = snapshots.get_mut(&snapshot.id)
                                        {
                                            let update =
                                                snapshot.build_update(old_snapshot, project_id);
                                            *old_snapshot = snapshot;
                                            for update in split_repository_update(update) {
                                                client.send(update)?;
                                            }
                                        } else {
                                            let update = snapshot.initial_update(project_id);
                                            for update in split_repository_update(update) {
                                                client.send(update)?;
                                            }
                                            snapshots.insert(snapshot.id, snapshot);
                                        }
                                    }
                                    DownstreamUpdate::RemoveRepository(id) => {
                                        client.send(proto::RemoveRepository {
                                            project_id,
                                            id: id.to_proto(),
                                        })?;
                                    }
                                }
                            }
                            anyhow::Ok(())
                        })
                        .await
                        .ok();
                        this.update(cx, |this, _| {
                            if let GitStoreState::Local {
                                downstream: downstream_client,
                                ..
                            } = &mut this.state
                            {
                                downstream_client.take();
                            } else {
                                unreachable!("unshared called on remote store");
                            }
                        })
                    }),
                });
            }
        }
    }

    pub fn unshared(&mut self, _cx: &mut Context<Self>) {
        match &mut self.state {
            GitStoreState::Local {
                downstream: downstream_client,
                ..
            } => {
                downstream_client.take();
            }
            GitStoreState::Remote {
                downstream: downstream_client,
                ..
            } => {
                downstream_client.take();
            }
        }
        self.shared_diffs.clear();
    }

    pub(crate) fn forget_shared_diffs_for(&mut self, peer_id: &proto::PeerId) {
        self.shared_diffs.remove(peer_id);
    }

    pub fn active_repository(&self) -> Option<Entity<Repository>> {
        self.active_repo_id
            .as_ref()
            .map(|id| self.repositories[id].clone())
    }

    fn file_is_symlink(file: &File, cx: &App) -> bool {
        file.worktree
            .read(cx)
            .entry_for_path(&file.path)
            .is_some_and(|entry| entry.canonical_path.is_some())
    }

    fn buffer_is_symlink(buffer: &Entity<Buffer>, cx: &App) -> bool {
        File::from_dyn(buffer.read(cx).file()).is_some_and(|file| Self::file_is_symlink(file, cx))
    }

    pub fn open_unstaged_diff(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<BufferDiff>>> {
        let buffer_id = buffer.read(cx).remote_id();
        if let Some(diff_state) = self.diffs.get(&buffer_id)
            && let Some(unstaged_diff) = diff_state
                .read(cx)
                .unstaged_diff
                .as_ref()
                .and_then(|weak| weak.upgrade())
        {
            // If this unstaged diff was first opened as the uncommitted diff's
            // secondary, its index text wasn't highlighted. Enable it now and
            // recalc so the language gets applied to the deleted (base) side.
            diff_state.update(cx, |diff_state, cx| {
                if !diff_state.index_text_buffer_language_enabled {
                    diff_state.index_text_buffer_language_enabled = true;
                    let buffer_snapshot = buffer.read(cx).text_snapshot();
                    diff_state.recalculate_diffs(buffer_snapshot, cx);
                }
            });
            if let Some(task) =
                diff_state.update(cx, |diff_state, _| diff_state.wait_for_recalculation())
            {
                return cx.background_executor().spawn(async move {
                    task.await;
                    Ok(unstaged_diff)
                });
            }
            return Task::ready(Ok(unstaged_diff));
        }

        let Some((repo, repo_path)) =
            self.repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
        else {
            return Task::ready(Err(anyhow!("failed to find git repository for buffer")));
        };

        let is_symlink = Self::buffer_is_symlink(&buffer, cx);
        let task = self
            .loading_diffs
            .entry((buffer_id, DiffKind::Unstaged))
            .or_insert_with(|| {
                let staged_text = if is_symlink {
                    Task::ready(Ok(None))
                } else {
                    repo.update(cx, |repo, cx| {
                        repo.load_staged_text(buffer_id, repo_path, cx)
                    })
                };
                cx.spawn(async move |this, cx| {
                    Self::open_diff_internal(
                        this,
                        DiffKind::Unstaged,
                        staged_text.await.map(DiffBasesChange::SetIndex),
                        buffer,
                        cx,
                    )
                    .await
                    .map_err(Arc::new)
                })
                .shared()
            })
            .clone();

        cx.background_spawn(async move { task.await.map_err(|e| anyhow!("{e}")) })
    }

    /// Opens the staged (HEAD-vs-index) diff for the given buffer, along with
    /// the index text buffer that is the diff's main buffer.
    pub fn open_staged_diff(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(Entity<BufferDiff>, Entity<Buffer>)>> {
        let buffer_id = buffer.read(cx).remote_id();

        if let Some(diff_state) = self.diffs.get(&buffer_id)
            && let Some(staged_diff) = diff_state.read(cx).staged_diff_and_index_text_buffer()
        {
            if let Some(task) =
                diff_state.update(cx, |diff_state, _| diff_state.wait_for_recalculation())
            {
                return cx.background_executor().spawn(async move {
                    task.await;
                    Ok(staged_diff)
                });
            }
            return Task::ready(Ok(staged_diff));
        }

        let Some((repo, repo_path)) =
            self.repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
        else {
            return Task::ready(Err(anyhow!("failed to find git repository for buffer")));
        };

        let task = self
            .loading_diffs
            .entry((buffer_id, DiffKind::Staged))
            .or_insert_with(|| {
                let changes = repo.update(cx, |repo, cx| {
                    repo.load_committed_text(buffer_id, repo_path, cx)
                });

                cx.spawn(async move |this, cx| {
                    Self::open_diff_internal(this, DiffKind::Staged, changes.await, buffer, cx)
                        .await
                        .map_err(Arc::new)
                })
                .shared()
            })
            .clone();

        cx.spawn(async move |this, cx| {
            let diff = task.await.map_err(|e| anyhow!("{e}"))?;
            this.update(cx, |this, cx| {
                let index_text_buffer = this
                    .diffs
                    .get(&buffer_id)
                    .and_then(|diff_state| {
                        let (_, index_text_buffer) = diff_state.read(cx).staged_diff.as_ref()?;
                        Some(index_text_buffer.clone())
                    })
                    .context("index text buffer missing after opening staged diff")?;
                Ok((diff, index_text_buffer))
            })?
        })
    }

    /// Stages the worktree changes covered by `worktree_ranges`, acting on the
    /// given unstaged (index-vs-worktree) diff. Used by both the unstaged-changes
    /// view and the uncommitted (gutter) controls: "stage" means the same index
    /// change regardless of which view it was invoked from, so callers holding an
    /// uncommitted diff pass its unstaged secondary.
    ///
    /// Decomposes the worktree region into the unstaged hunks it covers, so no
    /// worktree->index projection is needed. Optimistically suppresses the staged
    /// hunks from the unstaged diff and, if the uncommitted diff happens to be
    /// open, marks the corresponding uncommitted hunks as staging.
    pub fn stage_hunks(
        &mut self,
        buffer: Entity<Buffer>,
        unstaged_diff: Entity<BufferDiff>,
        worktree_ranges: Vec<Range<Anchor>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let selections = worktree_ranges
            .into_iter()
            .map(|buffer_range| DiffHunkSelection {
                buffer_range,
                diff_base_byte_range: 0..0,
                whitespace_diff_filter: WhitespaceDiffFilter::Disabled,
            })
            .collect();
        self.stage_hunk_selections(buffer, unstaged_diff, selections, cx)
    }

    /// Resolves once Git has written the index. An error means the hunks were
    /// not staged.
    pub fn stage_hunk_selections(
        &mut self,
        buffer: Entity<Buffer>,
        unstaged_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if hunk_selections.is_empty() {
            return Task::ready(Ok(()));
        }
        match self.set_pending_stage(buffer, unstaged_diff, hunk_selections, cx) {
            Ok((buffer_id, requested_edits)) => {
                self.write_optimistic_index(buffer_id, requested_edits, cx)
            }
            Err(error) => Task::ready(Err(error)),
        }
    }

    /// Marks the selected hunks as staging and records the index edits that
    /// stage them, returning the buffer whose index text to write and what
    /// the stage asked the index to hold.
    fn set_pending_stage(
        &mut self,
        buffer: Entity<Buffer>,
        unstaged_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Result<(BufferId, RequestedIndexEdits)> {
        let buffer_snapshot = buffer.read(cx).snapshot();
        let buffer_id = buffer_snapshot.remote_id();
        let file_exists = buffer_snapshot
            .file()
            .is_some_and(|file| file.disk_state().exists());

        let unstaged_snapshot = unstaged_diff.read(cx).snapshot(cx);
        if !hunk_selections.iter().all(|selection| {
            unstaged_snapshot.has_diff_for_whitespace_filter(selection.whitespace_diff_filter)
        }) {
            return Err(WhitespaceModePending.into());
        }

        // Decompose: the unstaged hunks the worktree region covers carry the
        // index range directly. Sorting by buffer offset also sorts by index
        // offset, since the hunks are non-overlapping. We read the raw hunks
        // (ignoring optimistic suppression) so that re-staging a hunk that was
        // optimistically staged and then unstaged still finds it. The footprints
        // let the patch drop earlier edits the region covers even where the raw
        // diff is empty (re-staging a hunk that is staged on disk but
        // optimistically unstaged).
        let mut unstaged_hunks = Vec::new();
        let mut index_footprints = Vec::new();
        for selection in &hunk_selections {
            let selection_offset = selection.buffer_range.to_offset(&buffer_snapshot);
            let full_buffer =
                selection.buffer_range.start.is_min() && selection.buffer_range.end.is_max();
            let has_exact_match = selection_has_exact_hunk_match(
                &unstaged_snapshot,
                selection,
                &selection_offset,
                &buffer_snapshot,
            );
            unstaged_hunks.extend(
                unstaged_snapshot
                    .raw_hunks_intersecting_range_for_whitespace_filter(
                        selection.buffer_range.clone(),
                        &buffer_snapshot,
                        selection.whitespace_diff_filter,
                    )
                    .filter(|hunk| {
                        hunk_selection_matches(
                            &hunk.buffer_range.to_offset(&buffer_snapshot),
                            &hunk.diff_base_byte_range,
                            &selection_offset,
                            &selection.diff_base_byte_range,
                            has_exact_match,
                            full_buffer,
                        )
                    }),
            );
            index_footprints.push(
                unstaged_snapshot.base_text_range_for_buffer_range_for_whitespace_filter(
                    selection.buffer_range.clone(),
                    &buffer_snapshot,
                    selection.whitespace_diff_filter,
                ),
            );
        }
        unstaged_hunks.sort_by_key(|hunk| {
            (
                hunk.buffer_range.start.to_offset(&buffer_snapshot),
                hunk.buffer_range.end.to_offset(&buffer_snapshot),
                hunk.diff_base_byte_range.start,
                hunk.diff_base_byte_range.end,
            )
        });
        unstaged_hunks.dedup_by(|a, b| {
            a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
        });

        // The uncommitted hunks the region covers get the optimistic
        // "staging" secondary status (free cross-view update).
        let uncommitted_diff = self.get_uncommitted_diff(buffer_id, cx);
        let mut uncommitted_hunks = Vec::new();
        if let Some(uncommitted_diff) = &uncommitted_diff {
            let uncommitted_snapshot = uncommitted_diff.read(cx).snapshot(cx);
            for selection in &hunk_selections {
                let selection_offset = selection.buffer_range.to_offset(&buffer_snapshot);
                let full_buffer =
                    selection.buffer_range.start.is_min() && selection.buffer_range.end.is_max();
                let has_exact_match = selection_has_exact_hunk_match(
                    &uncommitted_snapshot,
                    selection,
                    &selection_offset,
                    &buffer_snapshot,
                );
                uncommitted_hunks.extend(
                    uncommitted_snapshot
                        .hunks_intersecting_range_for_whitespace_filter(
                            selection.buffer_range.clone(),
                            &buffer_snapshot,
                            selection.whitespace_diff_filter,
                        )
                        .filter(|hunk| {
                            hunk.secondary_status != DiffHunkSecondaryStatus::NoSecondaryHunk
                                && hunk_selection_matches(
                                    &hunk.buffer_range.to_offset(&buffer_snapshot),
                                    &hunk.diff_base_byte_range,
                                    &selection_offset,
                                    &selection.diff_base_byte_range,
                                    has_exact_match,
                                    full_buffer,
                                )
                        }),
                );
            }
            uncommitted_hunks.sort_by_key(|hunk| {
                (
                    hunk.buffer_range.start.to_offset(&buffer_snapshot),
                    hunk.buffer_range.end.to_offset(&buffer_snapshot),
                    hunk.diff_base_byte_range.start,
                    hunk.diff_base_byte_range.end,
                )
            });
            uncommitted_hunks.dedup_by(|a, b| {
                a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
            });
        }

        let index_edits = if !file_exists {
            // The worktree file is gone: staging removes it from the index.
            None
        } else {
            Some(
                unstaged_hunks
                    .iter()
                    .map(|hunk| {
                        let worktree_range = hunk.buffer_range.to_offset(&buffer_snapshot);
                        let replacement: Arc<str> = Arc::from(
                            buffer_snapshot
                                .text_for_range(worktree_range)
                                .collect::<String>(),
                        );
                        (hunk.diff_base_byte_range.clone(), replacement)
                    })
                    .collect::<Vec<_>>(),
            )
        };

        let version = buffer_snapshot.version().clone();
        let unstaged_pending = pending_hunks(&unstaged_hunks, &version, PendingSense::Suppress);
        let uncommitted_pending = pending_hunks(
            &uncommitted_hunks,
            &version,
            PendingSense::SetSecondaryStatus { stage: true },
        );
        drop(unstaged_snapshot);

        let diff_state = self
            .diffs
            .get(&buffer_id)
            .cloned()
            .context("failed to find git state for buffer")?;
        let removed = diff_state.update(cx, |diff_state, _| {
            let removed = diff_state.remove_overlapping_pending_index_edits(&index_footprints);
            diff_state.insert_pending_index_edits(index_edits.clone());
            removed
        });
        let cancelled = match &index_edits {
            Some(index_edits) => removed
                .into_iter()
                .filter(|removed| {
                    !index_edits
                        .iter()
                        .any(|(range, _)| index_ranges_touch(range, removed))
                })
                .collect(),
            None => Vec::new(),
        };

        if let Some(uncommitted_diff) = uncommitted_diff {
            uncommitted_diff.update(cx, |diff, cx| {
                diff.set_pending_hunks(&uncommitted_pending, &buffer_snapshot, cx);
            });
        }
        unstaged_diff.update(cx, |diff, cx| {
            diff.set_pending_hunks(&unstaged_pending, &buffer_snapshot, cx);
        });
        Ok((
            buffer_id,
            RequestedIndexEdits {
                edits: index_edits,
                cancelled,
            },
        ))
    }

    /// Unstages the worktree changes covered by `worktree_ranges`, acting on the
    /// given uncommitted (HEAD-vs-worktree) diff, invoked from the uncommitted
    /// (gutter) controls. Uses the worktree->index projection (the hard part)
    /// because the acted-on hunks are HEAD-vs-worktree.
    pub fn unstage_uncommitted_hunks(
        &mut self,
        buffer: Entity<Buffer>,
        uncommitted_diff: Entity<BufferDiff>,
        worktree_ranges: Vec<Range<Anchor>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let selections = worktree_ranges
            .into_iter()
            .map(|buffer_range| DiffHunkSelection {
                buffer_range,
                diff_base_byte_range: 0..0,
                whitespace_diff_filter: WhitespaceDiffFilter::Disabled,
            })
            .collect();
        self.unstage_uncommitted_hunk_selections(buffer, uncommitted_diff, selections, cx)
    }

    /// Resolves once Git has written the index. An error means the hunks were
    /// not unstaged.
    pub fn unstage_uncommitted_hunk_selections(
        &mut self,
        buffer: Entity<Buffer>,
        uncommitted_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if hunk_selections.is_empty() {
            return Task::ready(Ok(()));
        }
        match self.set_pending_uncommitted_unstage(buffer, uncommitted_diff, hunk_selections, cx) {
            Ok((buffer_id, requested_edits)) => {
                self.write_optimistic_index(buffer_id, requested_edits, cx)
            }
            Err(error) => Task::ready(Err(error)),
        }
    }

    /// Marks the selected uncommitted hunks as unstaging and records the index
    /// edits that unstage them, returning the buffer whose index text to write
    /// and what the unstage asked the index to hold.
    fn set_pending_uncommitted_unstage(
        &mut self,
        buffer: Entity<Buffer>,
        uncommitted_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Result<(BufferId, RequestedIndexEdits)> {
        let buffer_snapshot = buffer.read(cx).snapshot();
        let buffer_id = buffer_snapshot.remote_id();
        let file_exists = buffer_snapshot
            .file()
            .is_some_and(|file| file.disk_state().exists());

        let uncommitted_snapshot = uncommitted_diff.read(cx).snapshot(cx);
        let unstaged_snapshot = uncommitted_snapshot
            .secondary_diff()
            .context("diff has no unstaged secondary")?;

        let whitespace_diff_filter = hunk_selections
            .iter()
            .map(|selection| selection.whitespace_diff_filter)
            .find(|filter| filter.is_enabled())
            .unwrap_or_default();

        let mut hunks = Vec::new();
        for selection in &hunk_selections {
            let selection_offset = selection.buffer_range.to_offset(&buffer_snapshot);
            let full_buffer =
                selection.buffer_range.start.is_min() && selection.buffer_range.end.is_max();
            let has_exact_match = selection_has_exact_hunk_match(
                &uncommitted_snapshot,
                selection,
                &selection_offset,
                &buffer_snapshot,
            );
            hunks.extend(
                uncommitted_snapshot
                    .hunks_intersecting_range_for_whitespace_filter(
                        selection.buffer_range.clone(),
                        &buffer_snapshot,
                        selection.whitespace_diff_filter,
                    )
                    .filter(|hunk| {
                        hunk_selection_matches(
                            &hunk.buffer_range.to_offset(&buffer_snapshot),
                            &hunk.diff_base_byte_range,
                            &selection_offset,
                            &selection.diff_base_byte_range,
                            has_exact_match,
                            full_buffer,
                        )
                    }),
            );
        }
        hunks.sort_by_key(|hunk| {
            (
                hunk.buffer_range.start.to_offset(&buffer_snapshot),
                hunk.buffer_range.end.to_offset(&buffer_snapshot),
                hunk.diff_base_byte_range.start,
                hunk.diff_base_byte_range.end,
            )
        });
        hunks.dedup_by(|a, b| {
            a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
        });

        let (index_edits, pending) = uncommitted_snapshot
            .compute_uncommitted_index_edits_for_whitespace_filter(
                unstaged_snapshot,
                false,
                &hunks,
                &buffer_snapshot,
                file_exists,
                whitespace_diff_filter,
            )?;
        drop(uncommitted_snapshot);

        let diff_state = self
            .diffs
            .get(&buffer_id)
            .cloned()
            .context("failed to find git state for buffer")?;
        diff_state.update(cx, |diff_state, _| {
            diff_state.insert_pending_index_edits(index_edits.clone())
        });

        uncommitted_diff.update(cx, |diff, cx| {
            diff.set_pending_hunks(&pending, &buffer_snapshot, cx);
        });
        Ok((
            buffer_id,
            RequestedIndexEdits {
                edits: index_edits,
                cancelled: Vec::new(),
            },
        ))
    }

    /// Unstages staged (HEAD-vs-index) hunks covered by `index_ranges` (in the
    /// index text buffer's coordinates), acting on the given staged diff,
    /// invoked from the staged-changes view. The acted-on hunks already carry
    /// an index range, so no projection is needed; optimistically suppresses
    /// them from the staged diff.
    pub fn unstage_staged_hunks(
        &mut self,
        staged_diff: Entity<BufferDiff>,
        index_ranges: Vec<Range<Anchor>>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let selections = index_ranges
            .into_iter()
            .map(|buffer_range| DiffHunkSelection {
                buffer_range,
                diff_base_byte_range: 0..0,
                whitespace_diff_filter: WhitespaceDiffFilter::Disabled,
            })
            .collect();
        self.unstage_staged_hunk_selections(staged_diff, selections, cx)
    }

    /// Resolves once Git has written the index. An error means the hunks were
    /// not unstaged.
    pub fn unstage_staged_hunk_selections(
        &mut self,
        staged_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if hunk_selections.is_empty() {
            return Task::ready(Ok(()));
        }
        match self.set_pending_staged_unstage(staged_diff, hunk_selections, cx) {
            Ok((buffer_id, requested_edits)) => {
                self.write_optimistic_index(buffer_id, requested_edits, cx)
            }
            Err(error) => Task::ready(Err(error)),
        }
    }

    /// Marks the selected staged hunks as unstaging and records the index
    /// edits that unstage them, returning the buffer whose index text to write
    /// and what the unstage asked the index to hold.
    fn set_pending_staged_unstage(
        &mut self,
        staged_diff: Entity<BufferDiff>,
        hunk_selections: Vec<DiffHunkSelection>,
        cx: &mut Context<Self>,
    ) -> Result<(BufferId, RequestedIndexEdits)> {
        let index_buffer_id = staged_diff.read(cx).buffer_id;
        let buffer_id = *self
            .buffer_ids_by_index_text_buffer_id
            .get(&index_buffer_id)
            .context("failed to find git state for index text buffer")?;
        let diff_state = self
            .diffs
            .get(&buffer_id)
            .cloned()
            .context("failed to find git state for buffer")?;
        let index_buffer = diff_state
            .read(cx)
            .index_text_buffer()
            .context("index text is not loaded")?;
        let index_snapshot = index_buffer.read(cx).text_snapshot();
        let staged_snapshot = staged_diff.read(cx).snapshot(cx);
        if !hunk_selections.iter().all(|selection| {
            staged_snapshot.has_diff_for_whitespace_filter(selection.whitespace_diff_filter)
        }) {
            return Err(WhitespaceModePending.into());
        }

        let mut hunks = Vec::new();
        for selection in &hunk_selections {
            let selection_offset = selection.buffer_range.to_offset(&index_snapshot);
            let full_buffer =
                selection.buffer_range.start.is_min() && selection.buffer_range.end.is_max();
            let has_exact_match = selection_has_exact_hunk_match(
                &staged_snapshot,
                selection,
                &selection_offset,
                &index_snapshot,
            );
            hunks.extend(
                staged_snapshot
                    .hunks_intersecting_range_for_whitespace_filter(
                        selection.buffer_range.clone(),
                        &index_snapshot,
                        selection.whitespace_diff_filter,
                    )
                    .filter(|hunk| {
                        hunk_selection_matches(
                            &hunk.buffer_range.to_offset(&index_snapshot),
                            &hunk.diff_base_byte_range,
                            &selection_offset,
                            &selection.diff_base_byte_range,
                            has_exact_match,
                            full_buffer,
                        )
                    }),
            );
        }
        hunks.sort_by_key(|hunk| {
            (
                hunk.buffer_range.start.to_offset(&index_snapshot),
                hunk.buffer_range.end.to_offset(&index_snapshot),
                hunk.diff_base_byte_range.start,
                hunk.diff_base_byte_range.end,
            )
        });
        hunks.dedup_by(|a, b| {
            a.buffer_range == b.buffer_range && a.diff_base_byte_range == b.diff_base_byte_range
        });

        let index_edits = staged_diff
            .read(cx)
            .unstage_staged_hunks(&hunks, &index_snapshot);
        let version = index_snapshot.version().clone();
        let pending = pending_hunks(&hunks, &version, PendingSense::Suppress);
        drop(staged_snapshot);

        diff_state.update(cx, |diff_state, _| {
            diff_state.insert_pending_index_edits(index_edits.clone())
        });
        staged_diff.update(cx, |diff, cx| {
            diff.set_pending_hunks(&pending, &index_snapshot, cx);
        });
        Ok((
            buffer_id,
            RequestedIndexEdits {
                edits: index_edits,
                cancelled: Vec::new(),
            },
        ))
    }

    fn recalculate_diffs_on_settings_change(&mut self, cx: &mut Context<Self>) {
        let mut to_recalculate = Vec::new();
        for (buffer_id, diff_state) in &self.diffs {
            let Some(buffer) = self.buffer_store.read(cx).get(*buffer_id) else {
                continue;
            };
            let buffer_ref = buffer.read(cx);
            let buffer_file = buffer_ref.file().cloned();
            let language_name = {
                let state = diff_state.read(cx);
                state.language.as_ref().map(|language| language.name())
            };
            let settings = LanguageSettings::resolve_for_file(
                buffer_file.as_ref(),
                language_name.as_ref(),
                cx,
            );
            diff_state.update(cx, |state, cx| {
                if state.file.is_none() && buffer_file.is_some() {
                    state.set_file(buffer_file, cx);
                }
                if state.last_whitespace_diff_mode != settings.whitespace_diff_mode
                    || state.last_word_diff_enabled != settings.word_diff_enabled
                {
                    to_recalculate.push((diff_state.clone(), buffer.clone()));
                }
            });
        }
        for (diff_state, buffer) in to_recalculate {
            let snapshot = buffer.read(cx).text_snapshot();
            diff_state.update(cx, |state, cx| {
                state.recalculate_diffs(snapshot, cx);
            });
        }
    }

    /// Derives the desired index text from the buffer's optimistic patch and
    /// writes it, resolving once Git has written it. `requested_edits` are
    /// what the stage or unstage this write is for asked the index to hold.
    fn write_optimistic_index(
        &mut self,
        buffer_id: BufferId,
        requested_edits: RequestedIndexEdits,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(diff_state) = self.diffs.get(&buffer_id) else {
            return Task::ready(Err(anyhow!("failed to find git state for buffer")));
        };
        let new_index_text = diff_state
            .read(cx)
            .pending_index_text(cx)
            .map(|rope| rope.to_string());
        self.write_index_text_for_buffer_id(buffer_id, new_index_text, requested_edits, cx)
    }

    pub fn open_diff_since(
        &mut self,
        oid: Option<git::Oid>,
        buffer: Entity<Buffer>,
        repo: Entity<Repository>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<BufferDiff>>> {
        let buffer_id = buffer.read(cx).remote_id();

        if let Some(diff_state) = self.diffs.get(&buffer_id)
            && let Some(oid_diff) = diff_state.read(cx).oid_diff(oid)
        {
            if let Some(task) =
                diff_state.update(cx, |diff_state, _| diff_state.wait_for_recalculation())
            {
                return cx.background_executor().spawn(async move {
                    task.await;
                    Ok(oid_diff)
                });
            }
            return Task::ready(Ok(oid_diff));
        }

        let diff_kind = DiffKind::SinceOid(oid);
        if let Some(task) = self.loading_diffs.get(&(buffer_id, diff_kind)) {
            let task = task.clone();
            return cx.background_spawn(async move { task.await.map_err(|e| anyhow!("{e}")) });
        }

        let task = cx
            .spawn(async move |this, cx| {
                let result: Result<Entity<BufferDiff>> = async {
                    let content: Option<Arc<str>> = match oid {
                        None => None,
                        Some(oid) => Some({
                            let mut content = repo
                                .update(cx, |repo, cx| repo.load_blob_content(oid, cx))
                                .await?;
                            text::LineEnding::normalize(&mut content);
                            content.into()
                        }),
                    };
                    let (buffer_snapshot, language_registry) = buffer.read_with(cx, |buffer, _| {
                        (buffer.snapshot(), buffer.language_registry())
                    });
                    let buffer_file = buffer_snapshot.file().cloned();
                    let buffer_version = buffer_snapshot.version.clone();
                    let buffer_diff = cx.new(|cx| {
                        let mut diff = BufferDiff::new(
                            &buffer_snapshot.text,
                            buffer_snapshot.language().cloned(),
                            language_registry,
                            cx,
                        );
                        diff.set_file(buffer_file.clone());
                        diff
                    });

                    buffer_diff
                        .update(cx, |buffer_diff, cx| {
                            buffer_diff.set_base_text(content.clone(), buffer_snapshot.text, cx)
                        })
                        .await;
                    let unstaged_diff = this
                        .update(cx, |this, cx| this.open_unstaged_diff(buffer.clone(), cx))?
                        .await?;
                    buffer_diff.update(cx, |buffer_diff, cx| {
                        buffer_diff.set_secondary_diff(unstaged_diff, cx);
                    });

                    let recalculation = this.update(cx, |this, cx| {
                        let git_store = cx.weak_entity();
                        let diff_state = this
                            .diffs
                            .entry(buffer_id)
                            .or_insert_with(|| cx.new(|cx| BufferGitState::new(git_store, cx)));

                        diff_state.update(cx, |state, cx| {
                            state.set_file(buffer_file, cx);
                            if let Some(oid) = oid {
                                if let Some(content) = content {
                                    state.oid_texts.insert(oid, content);
                                }
                            }
                            state.oid_diffs.insert(oid, buffer_diff.downgrade());
                            let buffer = buffer.read(cx);
                            if buffer.version() != buffer_version {
                                state.recalculate_diffs(buffer.text_snapshot(), cx);
                            }
                            state.wait_for_recalculation()
                        })
                    })?;
                    if let Some(recalculation) = recalculation {
                        recalculation.await;
                    }

                    Ok(buffer_diff)
                }
                .await;
                // Remove the entry on failure too, so the next call retries the load.
                this.update(cx, |this, _| {
                    this.loading_diffs.remove(&(buffer_id, diff_kind));
                })
                .ok();
                result.map_err(Arc::new)
            })
            .shared();

        self.loading_diffs
            .insert((buffer_id, diff_kind), task.clone());
        cx.background_spawn(async move { task.await.map_err(|e| anyhow!("{e}")) })
    }

    /// Opens the diff that editors display in the gutter: the uncommitted diff
    /// when the diff base is HEAD, otherwise a diff against the base blob.
    pub fn open_display_diff(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<BufferDiff>>> {
        let mut branch_base = None;
        if self.diff_base == GitDiffBaseSetting::DefaultBranch
            && let Some((repo, repo_path)) =
                self.repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
            && let Some((buffers, _)) = self
                .display_diffs
                .get(&repo.read(cx).id)
                .and_then(|state| state.buffers.as_ref())
        {
            let buffers = buffers.read(cx);
            // The inner `None` means the file was added since the base and
            // diffs against empty content.
            let base_oid = buffers.base_oid_for_path(&repo_path).or_else(|| {
                buffers
                    .status_for_path(&repo_path, cx)
                    .is_some_and(FileStatus::is_created)
                    .then_some(None)
            });
            if let Some(oid) = base_oid {
                branch_base = Some((repo, oid));
            }
        }
        match branch_base {
            Some((repo, oid)) => self.open_diff_since(oid, buffer, repo, cx),
            None => self.open_uncommitted_diff(buffer, cx),
        }
    }

    #[ztracing::instrument(skip_all)]
    pub fn open_uncommitted_diff(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<BufferDiff>>> {
        let buffer_id = buffer.read(cx).remote_id();

        if let Some(diff_state) = self.diffs.get(&buffer_id)
            && let Some(uncommitted_diff) = diff_state
                .read(cx)
                .uncommitted_diff
                .as_ref()
                .and_then(|weak| weak.upgrade())
        {
            if let Some(task) =
                diff_state.update(cx, |diff_state, _| diff_state.wait_for_recalculation())
            {
                return cx.background_executor().spawn(async move {
                    task.await;
                    Ok(uncommitted_diff)
                });
            }
            return Task::ready(Ok(uncommitted_diff));
        }

        let Some((repo, repo_path)) =
            self.repository_and_path_for_buffer_id(buffer.read(cx).remote_id(), cx)
        else {
            return Task::ready(Err(anyhow!("failed to find git repository for buffer")));
        };

        let is_symlink = Self::buffer_is_symlink(&buffer, cx);
        let task = self
            .loading_diffs
            .entry((buffer_id, DiffKind::Uncommitted))
            .or_insert_with(|| {
                let changes = if is_symlink {
                    Task::ready(Ok(DiffBasesChange::SetBoth(None)))
                } else {
                    repo.update(cx, |repo, cx| {
                        repo.load_committed_text(buffer_id, repo_path, cx)
                    })
                };

                // todo(lw): hot foreground spawn
                cx.spawn(async move |this, cx| {
                    Self::open_diff_internal(this, DiffKind::Uncommitted, changes.await, buffer, cx)
                        .await
                        .map_err(Arc::new)
                })
                .shared()
            })
            .clone();

        cx.background_spawn(async move { task.await.map_err(|e| anyhow!("{e}")) })
    }

    #[ztracing::instrument(skip_all)]
    async fn open_diff_internal(
        this: WeakEntity<Self>,
        kind: DiffKind,
        texts: Result<DiffBasesChange>,
        buffer_entity: Entity<Buffer>,
        cx: &mut AsyncApp,
    ) -> Result<Entity<BufferDiff>> {
        let diff_bases_change = match texts {
            Err(e) => {
                this.update(cx, |this, cx| {
                    let buffer = buffer_entity.read(cx);
                    let buffer_id = buffer.remote_id();
                    this.loading_diffs.remove(&(buffer_id, kind));
                })?;
                return Err(e);
            }
            Ok(change) => change,
        };

        this.update(cx, |this, cx| {
            let buffer = buffer_entity.read(cx);
            let buffer_id = buffer.remote_id();
            let language = buffer.language().cloned();
            let language_registry = buffer.language_registry();
            let buffer_file = buffer.file().cloned();
            let index_text_file = buffer_file.as_ref().map(|file| {
                Arc::new(IndexTextFile::new(file.as_ref(), cx)) as Arc<dyn language::File>
            });
            let text_snapshot = buffer.text_snapshot();
            this.loading_diffs.remove(&(buffer_id, kind));

            let git_store = cx.weak_entity();
            let project = this.project.clone();
            let diff_state = this
                .diffs
                .entry(buffer_id)
                .or_insert_with(|| cx.new(|cx| BufferGitState::new(git_store.clone(), cx)));

            let existing_unstaged_diff = diff_state.read(cx).unstaged_diff();

            let mut staged_index_text_buffer = None;
            let diff = if kind == DiffKind::Unstaged
                && let Some(existing_unstaged_diff) = existing_unstaged_diff.clone()
            {
                existing_unstaged_diff
            } else {
                let diff = match kind {
                    DiffKind::Unstaged => {
                        let base_text_buffer = diff_state.update(cx, |diff_state, cx| {
                            diff_state.get_or_create_index_text_buffer(index_text_file.clone(), cx)
                        });
                        cx.new(|cx| {
                            let mut diff = BufferDiff::new_with_base_text_buffer(
                                &text_snapshot,
                                base_text_buffer,
                                cx,
                            );
                            diff.set_file(buffer_file.clone());
                            if let Some(project) = project.clone() {
                                diff.set_operations(Arc::new(GitDiffOperations { project, kind }));
                            }
                            diff
                        })
                    }
                    DiffKind::Staged => {
                        let (index_text_buffer, base_text_buffer) =
                            diff_state.update(cx, |diff_state, cx| {
                                (
                                    diff_state.get_or_create_index_text_buffer(
                                        index_text_file.clone(),
                                        cx,
                                    ),
                                    diff_state.get_or_create_head_text_buffer(cx),
                                )
                            });
                        index_text_buffer.update(cx, |index_text_buffer, cx| {
                            if let Some(language_registry) = language_registry.clone() {
                                index_text_buffer.set_language_registry(language_registry);
                            }
                            index_text_buffer.set_language_async(language.clone(), cx);
                        });
                        let index_text_snapshot = index_text_buffer.read(cx).text_snapshot();
                        staged_index_text_buffer = Some(index_text_buffer);
                        cx.new(|cx| {
                            let mut diff = BufferDiff::new_with_base_text_buffer(
                                &index_text_snapshot,
                                base_text_buffer,
                                cx,
                            );
                            diff.set_file(buffer_file.clone());
                            if let Some(project) = project.clone() {
                                diff.set_operations(Arc::new(GitDiffOperations { project, kind }));
                            }
                            diff
                        })
                    }
                    DiffKind::Uncommitted => {
                        let base_text_buffer = diff_state.update(cx, |diff_state, cx| {
                            diff_state.get_or_create_head_text_buffer(cx)
                        });
                        cx.new(|cx| {
                            let mut diff = BufferDiff::new_with_base_text_buffer(
                                &text_snapshot,
                                base_text_buffer,
                                cx,
                            );
                            diff.set_file(buffer_file.clone());
                            if let Some(project) = project.clone() {
                                diff.set_operations(Arc::new(GitDiffOperations { project, kind }));
                            }
                            diff
                        })
                    }
                    DiffKind::SinceOid(_) => {
                        unreachable!("open_diff_internal is not used for OID diffs")
                    }
                };
                diff
            };
            let rx = diff_state.update(cx, |diff_state, cx| {
                diff_state.language = language;
                diff_state.language_registry = language_registry;
                diff_state.set_file(buffer_file.clone(), cx);

                match kind {
                    DiffKind::Unstaged => {
                        diff_state.unstaged_diff = Some(diff.downgrade());
                        // The deleted (base) side of a standalone unstaged diff
                        // is the index, so highlight it. The recalc kicked off by
                        // `diff_bases_changed` below applies the language.
                        diff_state.index_text_buffer_language_enabled = true;
                    }
                    DiffKind::Staged => {
                        diff_state.index_text_buffer_language_enabled = true;
                        let index_text_buffer = staged_index_text_buffer
                            .take()
                            .context("index text buffer was not created for staged diff")?;
                        diff_state.staged_diff = Some((diff.downgrade(), index_text_buffer));
                    }
                    DiffKind::Uncommitted => {
                        let unstaged_diff = if let Some(diff) = existing_unstaged_diff {
                            diff
                        } else {
                            let base_text_buffer =
                                diff_state.get_or_create_index_text_buffer(index_text_file, cx);
                            let unstaged_diff = cx.new(|cx| {
                                let mut diff = BufferDiff::new_with_base_text_buffer(
                                    &text_snapshot,
                                    base_text_buffer,
                                    cx,
                                );
                                diff.set_file(buffer_file.clone());
                                if let Some(project) = project.clone() {
                                    diff.set_operations(Arc::new(GitDiffOperations {
                                        project,
                                        kind: DiffKind::Unstaged,
                                    }));
                                }
                                diff
                            });
                            diff_state.unstaged_diff = Some(unstaged_diff.downgrade());
                            unstaged_diff
                        };

                        diff.update(cx, |diff, cx| diff.set_secondary_diff(unstaged_diff, cx));
                        diff_state.uncommitted_diff = Some(diff.downgrade())
                    }
                    DiffKind::SinceOid(_) => {
                        unreachable!("open_diff_internal is not used for OID diffs")
                    }
                }

                diff_state.diff_bases_changed(text_snapshot, Some(diff_bases_change), cx);
                let rx = diff_state.wait_for_recalculation();

                anyhow::Ok(async move {
                    if let Some(rx) = rx {
                        rx.await;
                    }
                    Ok(diff)
                })
            });
            let diff_state = this.diffs.get(&buffer_id).cloned();
            if let Some(index_text_buffer) =
                diff_state.and_then(|diff_state| diff_state.read(cx).index_text_buffer())
            {
                this.buffer_ids_by_index_text_buffer_id
                    .insert(index_text_buffer.read(cx).remote_id(), buffer_id);
            }
            rx
        })??
        .await
    }

    pub fn get_unstaged_diff(&self, buffer_id: BufferId, cx: &App) -> Option<Entity<BufferDiff>> {
        let diff_state = self.diffs.get(&buffer_id)?;
        diff_state.read(cx).unstaged_diff.as_ref()?.upgrade()
    }

    pub fn get_uncommitted_diff(
        &self,
        buffer_id: BufferId,
        cx: &App,
    ) -> Option<Entity<BufferDiff>> {
        let diff_state = self.diffs.get(&buffer_id)?;
        diff_state.read(cx).uncommitted_diff.as_ref()?.upgrade()
    }

    /// Whether this buffer's index text is known to match its committed text
    /// without comparing contents, i.e. whether the texts share one allocation.
    /// In a downstream project, this can only be true if the upstream sent
    /// `Mode::IndexMatchesHead`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn index_matches_head_for_buffer(&self, buffer_id: BufferId, cx: &App) -> bool {
        self.diffs
            .get(&buffer_id)
            .is_some_and(|diff_state| diff_state.read(cx).index_matches_head())
    }

    pub fn open_conflict_set(
        &mut self,
        buffer: Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Entity<ConflictSet>> {
        let buffer_id = buffer.read(cx).remote_id();

        if let Some(git_state) = self.diffs.get(&buffer_id)
            && let Some(conflict_set) = git_state
                .read(cx)
                .conflict_set
                .as_ref()
                .and_then(|weak| weak.upgrade())
        {
            let conflict_set = conflict_set;
            let buffer_snapshot = buffer.read(cx).text_snapshot();

            let rx = git_state.update(cx, |state, cx| {
                state.reparse_conflict_markers(buffer_snapshot, cx)
            });

            return cx.spawn(async move |_, _| {
                rx.await.ok();
                conflict_set
            });
        }

        let is_unmerged = self
            .repository_and_path_for_buffer_id(buffer_id, cx)
            .is_some_and(|(repo, path)| repo.read(cx).snapshot.has_conflict(&path));
        let git_store = cx.weak_entity();
        let buffer_git_state = self
            .diffs
            .entry(buffer_id)
            .or_insert_with(|| cx.new(|cx| BufferGitState::new(git_store, cx)));
        let conflict_set = cx.new(|cx| ConflictSet::new(buffer_id, is_unmerged, cx));

        self._subscriptions
            .push(cx.subscribe(&conflict_set, |_, _, _, cx| {
                cx.emit(GitStoreEvent::ConflictsUpdated);
            }));

        let rx = buffer_git_state.update(cx, |state, cx| {
            state.conflict_set = Some(conflict_set.downgrade());
            let buffer_snapshot = buffer.read(cx).text_snapshot();
            state.reparse_conflict_markers(buffer_snapshot, cx)
        });

        cx.spawn(async move |_, _| {
            rx.await.ok();
            conflict_set
        })
    }

    pub fn project_path_git_status(
        &self,
        project_path: &ProjectPath,
        cx: &App,
    ) -> Option<FileStatus> {
        let (repo, repo_path) = self.repository_and_path_for_project_path(project_path, cx)?;
        Some(repo.read(cx).status_for_path(&repo_path)?.status)
    }

    /// Blames a buffer.
    pub fn blame_buffer(
        &self,
        buffer: &Entity<Buffer>,
        version: Option<clock::Global>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Blame>>> {
        let buffer = buffer.read(cx);
        let Some((repo, repo_path)) =
            self.repository_and_path_for_buffer_id(buffer.remote_id(), cx)
        else {
            return Task::ready(Err(anyhow!("failed to find a git repository for buffer")));
        };
        let content = match &version {
            Some(version) => buffer.rope_for_version(version),
            None => buffer.as_rope().clone(),
        };
        let line_ending = buffer.line_ending();
        let version = version.unwrap_or(buffer.version());
        let buffer_id = buffer.remote_id();
        let head_blame = blame_at_head(
            repo.read(cx),
            repo_path.clone(),
            buffer,
            content.clone(),
            cx,
        );

        let repo = repo.downgrade();
        cx.spawn(async move |_, cx| {
            if let Some(blame) = head_blame.await? {
                return Ok(Some(blame));
            }
            let repository_state = repo
                .update(cx, |repo, _| repo.repository_state.clone())?
                .await
                .map_err(|err| anyhow::anyhow!(err))?;
            match repository_state {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => backend
                    .blame(repo_path.clone(), content, line_ending)
                    .await
                    .with_context(|| format!("Failed to blame {:?}", repo_path.as_ref()))
                    .map(Some),
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::BlameBuffer {
                            project_id: project_id.to_proto(),
                            buffer_id: buffer_id.into(),
                            version: serialize_version(&version),
                        })
                        .await?;
                    Ok(deserialize_blame_buffer_response(response))
                }
            }
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn blame_buffer_at_head(
        &self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Blame>>> {
        let buffer = buffer.read(cx);
        let Some((repo, repo_path)) =
            self.repository_and_path_for_buffer_id(buffer.remote_id(), cx)
        else {
            return Task::ready(Err(anyhow!("failed to find a git repository for buffer")));
        };
        blame_at_head(
            repo.read(cx),
            repo_path,
            buffer,
            buffer.as_rope().clone(),
            cx,
        )
    }

    pub fn get_permalink_to_line(
        &self,
        buffer: &Entity<Buffer>,
        selection: Range<u32>,
        cx: &mut App,
    ) -> Task<Result<url::Url>> {
        let Some(file) = File::from_dyn(buffer.read(cx).file()) else {
            return Task::ready(Err(anyhow!("buffer has no file")));
        };

        let project_path = ProjectPath {
            worktree_id: file.worktree.read(cx).id(),
            path: file.path.clone(),
        };

        if let Some((repo, repo_path)) =
            self.repository_and_path_for_project_path(&project_path, cx)
        {
            return self.build_permalink(
                repo,
                repo_path,
                PermalinkTarget::Buffer {
                    buffer_id: buffer.read(cx).remote_id(),
                    selection,
                },
                cx,
            );
        }

        // If we're not in a Git repo, check whether this is a Rust source
        // file in the Cargo registry (presumably opened with go-to-definition
        // from a normal Rust file). If so, we can put together a permalink
        // using crate metadata.
        if buffer
            .read(cx)
            .language()
            .is_none_or(|lang| lang.name() != "Rust")
        {
            return Task::ready(Err(anyhow!("no permalink available")));
        }
        let GitStoreState::Local { fs, .. } = &self.state else {
            return Task::ready(Err(anyhow!("no permalink available")));
        };
        let fs = fs.clone();
        let file_path = file.worktree.read(cx).absolutize(&file.path);
        let provider_registry = GitHostingProviderRegistry::default_global(cx);
        cx.background_spawn(async move {
            get_permalink_in_rust_registry_src(fs.as_ref(), provider_registry, file_path, selection)
                .await
                .context("no permalink available")
        })
    }

    pub fn get_file_permalink(
        &self,
        project_path: &ProjectPath,
        cx: &mut App,
    ) -> Task<Result<url::Url>> {
        let Some((repo, repo_path)) = self.repository_and_path_for_project_path(project_path, cx)
        else {
            return Task::ready(Err(anyhow!("no permalink available")));
        };
        self.build_permalink(
            repo,
            repo_path,
            PermalinkTarget::File(project_path.clone()),
            cx,
        )
    }

    fn build_permalink(
        &self,
        repo: Entity<Repository>,
        repo_path: RepoPath,
        target: PermalinkTarget,
        cx: &mut App,
    ) -> Task<Result<url::Url>> {
        let branch = repo.read(cx).branch.clone();
        let remote = branch
            .as_ref()
            .and_then(|b| b.upstream.as_ref())
            .and_then(|b| b.remote_name())
            .unwrap_or("origin")
            .to_string();

        let rx = repo.update(cx, |repo, _| {
            repo.send_job("get_permalink", None, move |state, cx| async move {
                match state {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        let origin_url = backend
                            .remote_url(&remote)
                            .await
                            .with_context(|| format!("remote \"{remote}\" not found"))?;

                        let sha = backend.head_sha().await.context("reading HEAD SHA")?;

                        let provider_registry =
                            cx.update(GitHostingProviderRegistry::default_global);

                        let (provider, remote) =
                            parse_git_remote_url(provider_registry, &origin_url)
                                .context("parsing Git remote URL")?;

                        Ok(provider.build_permalink(
                            remote,
                            BuildPermalinkParams::new(&sha, &repo_path, target.selection()),
                        ))
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let permalink = match target {
                            PermalinkTarget::Buffer {
                                buffer_id,
                                selection,
                            } => {
                                client
                                    .request(proto::GetPermalinkToLine {
                                        project_id: project_id.to_proto(),
                                        buffer_id: buffer_id.into(),
                                        selection: Some(proto::Range {
                                            start: selection.start as u64,
                                            end: selection.end as u64,
                                        }),
                                    })
                                    .await?
                                    .permalink
                            }
                            PermalinkTarget::File(project_path) => {
                                client
                                    .request(proto::GetFilePermalink {
                                        project_id: project_id.to_proto(),
                                        path: Some(project_path.to_proto()),
                                    })
                                    .await?
                                    .permalink
                            }
                        };

                        url::Url::parse(&permalink).context("failed to parse permalink")
                    }
                }
            })
        });
        cx.spawn(|_: &mut AsyncApp| async move { rx.await? })
    }

    fn downstream_client(&self) -> Option<(AnyProtoClient, ProjectId)> {
        match &self.state {
            GitStoreState::Local {
                downstream: downstream_client,
                ..
            } => downstream_client
                .as_ref()
                .map(|state| (state.client.clone(), state.project_id)),
            GitStoreState::Remote {
                downstream: downstream_client,
                ..
            } => downstream_client.clone(),
        }
    }

    fn upstream_client(&self) -> Option<AnyProtoClient> {
        match &self.state {
            GitStoreState::Local { .. } => None,
            GitStoreState::Remote {
                upstream_client, ..
            } => Some(upstream_client.clone()),
        }
    }

    fn on_worktree_store_event(
        &mut self,
        worktree_store: Entity<WorktreeStore>,
        event: &WorktreeStoreEvent,
        cx: &mut Context<Self>,
    ) {
        let GitStoreState::Local {
            project_environment,
            downstream,
            fs,
            ..
        } = &self.state
        else {
            return;
        };

        match event {
            WorktreeStoreEvent::WorktreeUpdatedEntries(worktree_id, updated_entries) => {
                if let Some(worktree) = self
                    .worktree_store
                    .read(cx)
                    .worktree_for_id(*worktree_id, cx)
                {
                    let paths_by_git_repo =
                        self.process_updated_entries(&worktree, updated_entries, cx);
                    let downstream = downstream
                        .as_ref()
                        .map(|downstream| downstream.updates_tx.clone());
                    cx.spawn(async move |_, cx| {
                        let paths_by_git_repo = paths_by_git_repo.await;
                        for (repo, paths) in paths_by_git_repo {
                            repo.update(cx, |repo, cx| {
                                repo.paths_changed(paths, downstream.clone(), cx);
                            });
                        }
                    })
                    .detach();
                }
            }
            WorktreeStoreEvent::WorktreeUpdatedGitRepositories(worktree_id, changed_repos) => {
                let Some(worktree) = worktree_store.read(cx).worktree_for_id(*worktree_id, cx)
                else {
                    return;
                };
                log::debug!("received worktree update for repositories: {changed_repos:?}");
                self.update_repositories_from_worktree(
                    *worktree_id,
                    project_environment.clone(),
                    downstream
                        .as_ref()
                        .map(|downstream| downstream.updates_tx.clone()),
                    changed_repos.clone(),
                    fs.clone(),
                    cx,
                );
                self.local_worktree_git_repos_changed(worktree, changed_repos, cx);
            }
            WorktreeStoreEvent::WorktreeRemoved(_entity_id, worktree_id) => {
                self.parked_repositories
                    .retain(|parked| parked.worktree_id != *worktree_id);
                let repos_without_worktree: Vec<RepositoryId> = self
                    .worktree_ids
                    .iter_mut()
                    .filter_map(|(repo_id, worktree_ids)| {
                        worktree_ids.remove(worktree_id);
                        if worktree_ids.is_empty() {
                            Some(*repo_id)
                        } else {
                            None
                        }
                    })
                    .collect();
                let is_active_repo_removed = repos_without_worktree
                    .iter()
                    .any(|repo_id| self.active_repo_id == Some(*repo_id));

                for repo_id in &repos_without_worktree {
                    self.display_diffs.remove(repo_id);
                    self.repositories.remove(repo_id);
                    self.worktree_ids.remove(repo_id);
                    if let Some(updates_tx) =
                        downstream.as_ref().map(|downstream| &downstream.updates_tx)
                    {
                        updates_tx
                            .unbounded_send(DownstreamUpdate::RemoveRepository(*repo_id))
                            .ok();
                    }
                }

                if is_active_repo_removed {
                    self.select_fallback_active_repository(cx);
                }
                for repo_id in repos_without_worktree {
                    cx.emit(GitStoreEvent::RepositoryRemoved(repo_id));
                }
            }
            _ => {}
        }
    }

    fn select_fallback_active_repository(&mut self, cx: &mut Context<Self>) {
        self.active_repo_id = self.repositories.keys().next().copied();
        cx.emit(GitStoreEvent::ActiveRepositoryChanged(self.active_repo_id));
    }

    fn on_repository_event(
        &mut self,
        repo: Entity<Repository>,
        event: &RepositoryEvent,
        cx: &mut Context<Self>,
    ) {
        let id = repo.read(cx).id;
        let repo_snapshot = repo.read(cx).snapshot.clone();
        for (buffer_id, diff) in self.diffs.iter() {
            if let Some((buffer_repo, repo_path)) =
                self.repository_and_path_for_buffer_id(*buffer_id, cx)
                && buffer_repo == repo
            {
                diff.update(cx, |diff, cx| {
                    if let Some(conflict_set) = &diff.conflict_set {
                        let conflict_status_changed =
                            conflict_set.update(cx, |conflict_set, cx| {
                                let has_conflict = repo_snapshot.has_conflict(&repo_path);
                                conflict_set.set_has_conflict(has_conflict, cx)
                            })?;
                        if conflict_status_changed {
                            let buffer_store = self.buffer_store.read(cx);
                            if let Some(buffer) = buffer_store.get(*buffer_id) {
                                let _ = diff
                                    .reparse_conflict_markers(buffer.read(cx).text_snapshot(), cx);
                            }
                        }
                    }
                    anyhow::Ok(())
                })
                .ok();
            }
        }

        if matches!(event, RepositoryEvent::BranchListChanged) {
            self.refresh_diff_base_for_repo(id, cx);
        }

        cx.emit(GitStoreEvent::RepositoryUpdated(
            id,
            event.clone(),
            self.active_repo_id == Some(id),
        ))
    }

    fn on_jobs_updated(&mut self, _: Entity<Repository>, _: &JobsUpdated, cx: &mut Context<Self>) {
        cx.emit(GitStoreEvent::JobsUpdated)
    }

    fn repository_is_trusted(&self, repository_id: RepositoryId, cx: &mut Context<Self>) -> bool {
        let Some(worktree_ids) = self.worktree_ids.get(&repository_id) else {
            return false;
        };
        let Some(trusted_worktrees) = TrustedWorktrees::try_get_global(cx) else {
            return false;
        };

        worktree_ids.iter().any(|worktree_id| {
            trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                trusted_worktrees.can_trust(&self.worktree_store, *worktree_id, cx)
            })
        })
    }

    /// Update our list of repositories and schedule git scans in response to a notification from a worktree,
    fn update_repositories_from_worktree(
        &mut self,
        worktree_id: WorktreeId,
        project_environment: Entity<ProjectEnvironment>,
        updates_tx: Option<mpsc::UnboundedSender<DownstreamUpdate>>,
        updated_git_repositories: UpdatedGitRepositoriesSet,
        fs: Arc<dyn Fs>,
        cx: &mut Context<Self>,
    ) {
        let mut removed_ids = Vec::new();

        let is_trusted = TrustedWorktrees::try_get_global(cx)
            .map(|trusted_worktrees| {
                trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.can_trust(&self.worktree_store, worktree_id, cx)
                })
            })
            .unwrap_or(false);

        let mut sorted_updates = updated_git_repositories.iter().collect::<Vec<_>>();
        sorted_updates.sort_by_key(|update| {
            update
                .new_work_directory_abs_path
                .as_ref()
                .map(|work_directory_abs_path| work_directory_abs_path.components().count())
        });
        for update in sorted_updates {
            self.retarget_parked_repositories(update);

            if let Some((repo_id, existing)) = self
                .repositories
                .iter()
                .find(|(_, repo)| {
                    let existing_work_directory_abs_path = &repo.read(cx).work_directory_abs_path;
                    Some(existing_work_directory_abs_path)
                        == update.old_work_directory_abs_path.as_ref()
                        || Some(existing_work_directory_abs_path)
                            == update.new_work_directory_abs_path.as_ref()
                })
                .map(|(id, repo)| (*id, repo.clone()))
            {
                if let Some(new_work_directory_abs_path) =
                    update.new_work_directory_abs_path.clone()
                {
                    let mut merged_worktree_ids = self.take_parked_at(&new_work_directory_abs_path);
                    merged_worktree_ids.insert(worktree_id);
                    self.worktree_ids
                        .entry(repo_id)
                        .or_default()
                        .extend(merged_worktree_ids);
                    let path_changed = update.old_work_directory_abs_path.as_ref()
                        != update.new_work_directory_abs_path.as_ref();
                    if path_changed
                        && let Some(dot_git_abs_path) = update.dot_git_abs_path.clone()
                        && let Some(repository_dir_abs_path) =
                            update.repository_dir_abs_path.clone()
                        && let Some(common_dir_abs_path) = update.common_dir_abs_path.clone()
                    {
                        existing.update(cx, |existing, cx| {
                            existing.reinitialize_local_backend(
                                new_work_directory_abs_path,
                                dot_git_abs_path,
                                repository_dir_abs_path,
                                common_dir_abs_path,
                                project_environment.downgrade(),
                                fs.clone(),
                                is_trusted,
                                cx,
                            );
                            existing.schedule_scan(updates_tx.clone(), cx);
                        });
                    } else {
                        existing.update(cx, |existing, cx| {
                            existing.snapshot.work_directory_abs_path = new_work_directory_abs_path;
                            existing.schedule_scan(updates_tx.clone(), cx);
                        });
                    }
                } else {
                    if let Some(worktree_ids) = self.worktree_ids.get_mut(&repo_id) {
                        worktree_ids.remove(&worktree_id);
                        if worktree_ids.is_empty() {
                            removed_ids.push(repo_id);
                        }
                    }
                }
            } else if let UpdatedGitRepository {
                new_work_directory_abs_path: Some(work_directory_abs_path),
                dot_git_abs_path: Some(dot_git_abs_path),
                repository_dir_abs_path: Some(repository_dir_abs_path),
                common_dir_abs_path: Some(common_dir_abs_path),
                ..
            } = update
            {
                let Some(worktree) = self
                    .worktree_store
                    .read(cx)
                    .worktree_for_id(worktree_id, cx)
                else {
                    continue;
                };
                let parked_repository = ParkedRepository {
                    worktree_id,
                    work_directory_abs_path: work_directory_abs_path.clone(),
                    dot_git_abs_path: dot_git_abs_path.clone(),
                    repository_dir_abs_path: repository_dir_abs_path.clone(),
                    common_dir_abs_path: common_dir_abs_path.clone(),
                };
                if self.should_park_repository(&parked_repository, &worktree, cx) {
                    self.parked_repositories.retain(|parked| {
                        parked.worktree_id != parked_repository.worktree_id
                            || parked.work_directory_abs_path
                                != parked_repository.work_directory_abs_path
                    });
                    self.parked_repositories.push(parked_repository);
                } else {
                    self.register_local_repository(parked_repository, cx);
                }
            }
        }

        for id in removed_ids {
            if self.active_repo_id == Some(id) {
                self.active_repo_id = None;
                cx.emit(GitStoreEvent::ActiveRepositoryChanged(None));
            }
            self.display_diffs.remove(&id);
            self.repositories.remove(&id);
            if let Some(updates_tx) = updates_tx.as_ref() {
                updates_tx
                    .unbounded_send(DownstreamUpdate::RemoveRepository(id))
                    .ok();
            }
            cx.emit(GitStoreEvent::RepositoryRemoved(id));
        }
    }

    fn retarget_parked_repositories(&mut self, update: &UpdatedGitRepository) {
        match (
            &update.old_work_directory_abs_path,
            &update.new_work_directory_abs_path,
        ) {
            (Some(old_work_directory_abs_path), Some(new_work_directory_abs_path))
                if old_work_directory_abs_path != new_work_directory_abs_path =>
            {
                if let (
                    Some(dot_git_abs_path),
                    Some(repository_dir_abs_path),
                    Some(common_dir_abs_path),
                ) = (
                    &update.dot_git_abs_path,
                    &update.repository_dir_abs_path,
                    &update.common_dir_abs_path,
                ) {
                    for worktree_id in self.take_parked_at(old_work_directory_abs_path) {
                        let already_parked = self.parked_repositories.iter().any(|parked| {
                            parked.worktree_id == worktree_id
                                && parked.work_directory_abs_path == *new_work_directory_abs_path
                        });
                        if !already_parked {
                            self.parked_repositories.push(ParkedRepository {
                                worktree_id,
                                work_directory_abs_path: new_work_directory_abs_path.clone(),
                                dot_git_abs_path: dot_git_abs_path.clone(),
                                repository_dir_abs_path: repository_dir_abs_path.clone(),
                                common_dir_abs_path: common_dir_abs_path.clone(),
                            });
                        }
                    }
                } else {
                    self.parked_repositories.retain(|parked| {
                        &parked.work_directory_abs_path != old_work_directory_abs_path
                    });
                }
            }
            (Some(old_work_directory_abs_path), None) => {
                self.parked_repositories.retain(|parked| {
                    &parked.work_directory_abs_path != old_work_directory_abs_path
                });
            }
            _ => {}
        }
    }

    fn should_park_repository(
        &self,
        repository: &ParkedRepository,
        worktree: &Entity<Worktree>,
        cx: &App,
    ) -> bool {
        if !Self::parking_enabled(repository.worktree_id, cx) {
            return false;
        }
        let worktree = worktree.read(cx);
        if worktree.root_repo_common_dir().is_some() {
            return false;
        }
        let deep_enough = match repository
            .work_directory_abs_path
            .strip_prefix(worktree.abs_path())
        {
            Ok(relative_path) => relative_path.components().count() >= MIN_PARKED_REPOSITORY_DEPTH,
            Err(_) => false,
        };
        deep_enough
            && !self.repositories.values().any(|active_repository| {
                repository
                    .work_directory_abs_path
                    .starts_with(&active_repository.read(cx).work_directory_abs_path)
            })
            && !self.buffer_store.read(cx).buffers().any(|buffer| {
                buffer
                    .read(cx)
                    .project_path(cx)
                    .and_then(|project_path| {
                        self.worktree_store.read(cx).absolutize(&project_path, cx)
                    })
                    .is_some_and(|abs_path| {
                        abs_path.starts_with(&repository.work_directory_abs_path)
                    })
            })
    }

    fn parking_enabled(worktree_id: WorktreeId, cx: &App) -> bool {
        let settings_location = SettingsLocation {
            worktree_id,
            path: RelPath::empty(),
        };
        WorktreeSettings::get(Some(settings_location), cx)
            .file_scan_depth
            .is_some()
    }

    fn take_parked_at(&mut self, work_directory_abs_path: &Path) -> HashSet<WorktreeId> {
        let mut worktree_ids = HashSet::default();
        self.parked_repositories.retain(|parked| {
            if parked.work_directory_abs_path.as_ref() == work_directory_abs_path {
                worktree_ids.insert(parked.worktree_id);
                false
            } else {
                true
            }
        });
        worktree_ids
    }

    fn activate_parked_repositories(
        &mut self,
        mut should_activate: impl FnMut(&ParkedRepository) -> bool,
        cx: &mut Context<Self>,
    ) {
        if self.parked_repositories.is_empty() {
            return;
        }
        let (to_activate, to_keep) = mem::take(&mut self.parked_repositories)
            .into_iter()
            .partition::<Vec<_>, _>(|parked| should_activate(parked));
        self.parked_repositories = to_keep;
        for parked in to_activate {
            self.register_local_repository(parked, cx);
        }
    }

    fn activate_parked_repositories_where_parking_disabled(&mut self, cx: &mut Context<Self>) {
        let activatable_worktree_ids = self
            .parked_repositories
            .iter()
            .map(|parked| parked.worktree_id)
            .filter(|worktree_id| !Self::parking_enabled(*worktree_id, cx))
            .collect::<HashSet<_>>();
        if activatable_worktree_ids.is_empty() {
            return;
        }
        self.activate_parked_repositories(
            |parked| activatable_worktree_ids.contains(&parked.worktree_id),
            cx,
        );
    }

    fn register_local_repository(&mut self, repository: ParkedRepository, cx: &mut Context<Self>) {
        if !matches!(self.state, GitStoreState::Local { .. }) {
            return;
        }
        let mut worktree_ids = self.take_parked_at(&repository.work_directory_abs_path);
        worktree_ids.insert(repository.worktree_id);
        if let Some((&existing_id, _)) = self.repositories.iter().find(|(_, existing)| {
            existing.read(cx).work_directory_abs_path == repository.work_directory_abs_path
        }) {
            self.worktree_ids
                .entry(existing_id)
                .or_default()
                .extend(worktree_ids);
            self.activate_parked_repositories_under(&repository.work_directory_abs_path, cx);
            return;
        }
        let GitStoreState::Local {
            next_repository_id,
            downstream,
            project_environment,
            fs,
            ..
        } = &self.state
        else {
            return;
        };
        let updates_tx = downstream
            .as_ref()
            .map(|downstream| downstream.updates_tx.clone());
        let project_environment = project_environment.downgrade();
        let fs = fs.clone();
        let is_trusted = TrustedWorktrees::try_get_global(cx)
            .map(|trusted_worktrees| {
                trusted_worktrees.update(cx, |trusted_worktrees, cx| {
                    trusted_worktrees.can_trust(&self.worktree_store, repository.worktree_id, cx)
                })
            })
            .unwrap_or(false);

        let id = RepositoryId(next_repository_id.fetch_add(1, atomic::Ordering::Release));
        let git_store = cx.weak_entity();
        let object_read_limiter = self.object_read_limiter.clone();
        let repo = cx.new(|cx| {
            let mut repo = Repository::local(
                id,
                repository.work_directory_abs_path.clone(),
                repository.repository_dir_abs_path.clone(),
                repository.common_dir_abs_path.clone(),
                repository.dot_git_abs_path.clone(),
                project_environment,
                fs,
                is_trusted,
                git_store,
                object_read_limiter,
                cx,
            );
            if let Some(updates_tx) = updates_tx.as_ref() {
                // trigger an empty `UpdateRepository` to ensure remote active_repo_id is set correctly
                updates_tx
                    .unbounded_send(DownstreamUpdate::UpdateRepository(repo.snapshot()))
                    .ok();
            }
            repo.schedule_scan(updates_tx, cx);
            repo
        });
        self._subscriptions
            .push(cx.subscribe(&repo, Self::on_repository_event));
        self._subscriptions
            .push(cx.subscribe(&repo, Self::on_jobs_updated));
        self.repositories.insert(id, repo);
        self.worktree_ids.insert(id, worktree_ids);
        cx.emit(GitStoreEvent::RepositoryAdded);
        self.refresh_diff_base_for_repo(id, cx);
        self.active_repo_id.get_or_insert_with(|| {
            cx.emit(GitStoreEvent::ActiveRepositoryChanged(Some(id)));
            id
        });
        self.activate_parked_repositories_under(&repository.work_directory_abs_path, cx);
    }

    fn activate_parked_repositories_under(
        &mut self,
        work_directory_abs_path: &Path,
        cx: &mut Context<Self>,
    ) {
        self.activate_parked_repositories(
            |parked| {
                parked
                    .work_directory_abs_path
                    .starts_with(work_directory_abs_path)
            },
            cx,
        );
    }

    #[cfg(feature = "test-support")]
    pub fn parked_repositories(&self) -> &[ParkedRepository] {
        &self.parked_repositories
    }

    #[cfg(feature = "test-support")]
    pub fn activate_all_parked_repositories(&mut self, cx: &mut Context<Self>) {
        self.activate_parked_repositories(|_| true, cx);
    }

    fn activate_parked_repositories_for_buffer(
        &mut self,
        buffer: &Entity<Buffer>,
        cx: &mut Context<Self>,
    ) {
        if self.parked_repositories.is_empty() {
            return;
        }
        if let Some(abs_path) = buffer
            .read(cx)
            .project_path(cx)
            .and_then(|project_path| self.worktree_store.read(cx).absolutize(&project_path, cx))
        {
            self.activate_parked_repositories(
                |parked| abs_path.starts_with(&parked.work_directory_abs_path),
                cx,
            );
        }
    }

    fn on_trusted_worktrees_event(
        &mut self,
        _: Entity<TrustedWorktreesStore>,
        event: &TrustedWorktreesEvent,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state, GitStoreState::Local { .. }) {
            return;
        }

        let (is_trusted, event_paths) = match event {
            TrustedWorktreesEvent::Trusted(_, trusted_paths) => (true, trusted_paths),
            TrustedWorktreesEvent::Restricted(_, restricted_paths) => (false, restricted_paths),
        };

        for (repo_id, worktree_ids) in &self.worktree_ids {
            if worktree_ids
                .iter()
                .any(|worktree_id| event_paths.contains(&PathTrust::Worktree(*worktree_id)))
            {
                if let Some(repo) = self.repositories.get(repo_id) {
                    let repository_state = repo.read(cx).repository_state.clone();
                    cx.background_spawn(async move {
                        if let Ok(RepositoryState::Local(state)) = repository_state.await {
                            state.backend.set_trusted(is_trusted);
                        }
                    })
                    .detach();
                }
            }
        }
    }

    fn on_buffer_store_event(
        &mut self,
        _: Entity<BufferStore>,
        event: &BufferStoreEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            BufferStoreEvent::BufferAdded(buffer) => {
                self.activate_parked_repositories_for_buffer(buffer, cx);
                cx.subscribe(buffer, |this, buffer, event, cx| {
                    if let BufferEvent::LanguageChanged(_) = event {
                        let buffer_id = buffer.read(cx).remote_id();
                        if let Some(diff_state) = this.diffs.get(&buffer_id) {
                            diff_state.update(cx, |diff_state, cx| {
                                diff_state.buffer_language_changed(buffer, cx);
                            });
                        }
                    }
                })
                .detach();
            }
            BufferStoreEvent::SharedBufferClosed(peer_id, buffer_id) => {
                if let Some(diffs) = self.shared_diffs.get_mut(peer_id) {
                    diffs.remove(buffer_id);
                }
            }
            BufferStoreEvent::BufferDropped(buffer_id) => {
                self.diffs.remove(buffer_id);
                self.buffer_ids_by_index_text_buffer_id
                    .retain(|_, main_buffer_id| main_buffer_id != buffer_id);
                for diffs in self.shared_diffs.values_mut() {
                    diffs.remove(buffer_id);
                }
            }
            BufferStoreEvent::BufferChangedFilePath { buffer, .. } => {
                self.activate_parked_repositories_for_buffer(buffer, cx);
                // Whenever a buffer's file path changes, it's possible that the
                // new path is actually a path that is being tracked by a git
                // repository. In that case, we'll want to update the buffer's
                // `BufferDiffState`, in case it already has one.
                let buffer_id = buffer.read(cx).remote_id();
                let diff_state = self.diffs.get(&buffer_id);
                let repo = self.repository_and_path_for_buffer_id(buffer_id, cx);

                if let Some(diff_state) = diff_state
                    && let Some((repo, repo_path)) = repo
                {
                    let buffer = buffer.clone();
                    let diff_state = diff_state.clone();
                    let is_symlink = Self::buffer_is_symlink(&buffer, cx);

                    cx.spawn(async move |_git_store, cx| {
                        async {
                            let diff_bases_change = if is_symlink {
                                DiffBasesChange::SetBoth(None)
                            } else {
                                repo.update(cx, |repo, cx| {
                                    repo.load_committed_text(buffer_id, repo_path, cx)
                                })
                                .await?
                            };

                            diff_state.update(cx, |diff_state, cx| {
                                let (buffer_snapshot, file) = {
                                    let buffer = buffer.read(cx);
                                    (buffer.text_snapshot(), buffer.file().cloned())
                                };
                                diff_state.set_file(file, cx);
                                diff_state.diff_bases_changed(
                                    buffer_snapshot,
                                    Some(diff_bases_change),
                                    cx,
                                );
                            });
                            anyhow::Ok(())
                        }
                        .await
                        .log_err();
                    })
                    .detach();
                }
            }
        }
    }

    pub fn recalculate_buffer_diffs(
        &mut self,
        buffers: Vec<Entity<Buffer>>,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = ()> + use<> {
        let mut futures = Vec::new();
        for buffer in buffers {
            if let Some(diff_state) = self.diffs.get_mut(&buffer.read(cx).remote_id()) {
                let buffer = buffer.read(cx).text_snapshot();
                diff_state.update(cx, |diff_state, cx| {
                    diff_state.recalculate_diffs(buffer.clone(), cx);
                    futures.extend(diff_state.wait_for_recalculation().map(FutureExt::boxed));
                });
                futures.push(diff_state.update(cx, |diff_state, cx| {
                    diff_state
                        .reparse_conflict_markers(buffer, cx)
                        .map(|_| {})
                        .boxed()
                }));
            }
        }
        async move {
            futures::future::join_all(futures).await;
        }
    }

    /// Writes `new_index_text`, built from the file's pending index edits,
    /// resolving once Git has written it. When this write fails or is skipped
    /// with a later write of the file already queued, nothing is rolled back,
    /// since the later write carries every edit still pending, and this write
    /// takes the later one's receipt: it succeeds if the write Git ran in the
    /// end still held `requested_edits`, what the stage or unstage this write
    /// is for asked the index to hold, and fails if a later change replaced
    /// them. Otherwise a failed write clears the buffer's pending staging
    /// state and reports `GitStoreEvent::IndexWriteError` whether or not the
    /// returned task is awaited.
    fn write_index_text_for_buffer_id(
        &mut self,
        buffer_id: BufferId,
        new_index_text: Option<String>,
        requested_edits: RequestedIndexEdits,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(diff_state) = self.diffs.get(&buffer_id).cloned() else {
            return Task::ready(Err(anyhow!("failed to find git state for buffer")));
        };
        let (hunk_staging_operation_count, carried_edits) =
            diff_state.update(cx, |diff_state, _| {
                diff_state.hunk_staging_operation_count += 1;
                (
                    diff_state.hunk_staging_operation_count,
                    diff_state.pending_index_edits.clone(),
                )
            });
        let Some((repo, path)) = self.repository_and_path_for_buffer_id(buffer_id, cx) else {
            return Task::ready(Err(anyhow!("buffer is not in a git repository")));
        };
        let (encoding, has_bom) = self
            .buffer_store
            .read(cx)
            .get(buffer_id)
            .map(|buffer| {
                let buffer = buffer.read(cx);
                (buffer.encoding(), buffer.has_bom())
            })
            .unwrap_or((encoding_rs::UTF_8, false));
        let recv = repo.update(cx, |repo, cx| {
            log::debug!("hunks changed for {}", path.as_unix_str());
            repo.spawn_set_index_text_job(
                path,
                new_index_text,
                encoding,
                has_bom,
                Some(hunk_staging_operation_count),
                cx,
            )
        });
        let (receipt_sender, receipt_receiver) = oneshot::channel();
        let receipt: IndexWriteReceipt = receipt_receiver.shared();
        let (result_sender, result_receiver) = oneshot::channel();
        diff_state.update(cx, |diff_state, _| {
            diff_state.latest_index_write = Some((hunk_staging_operation_count, receipt.clone()));
        });
        cx.spawn(async move |this, cx| {
            let error = match cx.background_spawn(recv).await {
                Ok(Ok(())) => {
                    receipt_sender.send(Ok(carried_edits)).ok();
                    result_sender.send(Ok(())).ok();
                    return;
                }
                Ok(Err(error)) => Some(error),
                Err(Canceled) => None,
            };
            let replaced = || {
                Arc::new(anyhow!(
                    "another change to the file replaced the index write"
                ))
            };
            // Whether Git skipped this write for the later one or this write
            // failed with the later one still to run, the later one carries
            // every edit still pending, so rolling them back here would drop
            // edits made since. It wrote what this write's stage or unstage
            // asked for only if no later change replaced those edits, such as
            // unstaging the hunk this staged. Other pending edits this write
            // carried belong to other operations, which judge them against
            // the same receipt, so it is passed on whatever this write's own
            // result.
            let later_write = this
                .read_with(cx, |this, cx| {
                    let (count, receipt) = this
                        .diffs
                        .get(&buffer_id)?
                        .read(cx)
                        .latest_index_write
                        .clone()?;
                    (count > hunk_staging_operation_count).then_some(receipt)
                })
                .ok()
                .flatten();
            if let Some(later_write) = later_write {
                let later_receipt = later_write.await.unwrap_or_else(|_| {
                    Err(Arc::new(anyhow!("the later index write was dropped")))
                });
                let result = match &later_receipt {
                    Ok(written) if carries_index_edits(written, &requested_edits) => Ok(()),
                    Ok(_) => Err(error.map_or_else(replaced, Arc::new)),
                    Err(later_error) => Err(later_error.clone()),
                };
                receipt_sender.send(later_receipt).ok();
                result_sender.send(result).ok();
                return;
            }
            let Some(error) = error else {
                receipt_sender.send(Err(replaced())).ok();
                result_sender.send(Err(replaced())).ok();
                return;
            };
            let message = format!("{error:#}");
            this.update(cx, |this, cx| {
                if let Some(diff_state) = this.diffs.get(&buffer_id).cloned() {
                    diff_state.update(cx, |diff_state, cx| {
                        diff_state.clear_pending_index_edits_and_hunks(cx);
                    });
                }
                cx.emit(GitStoreEvent::IndexWriteError(error));
            })
            .ok();
            let error = Arc::new(anyhow!(message));
            receipt_sender.send(Err(error.clone())).ok();
            result_sender.send(Err(error)).ok();
        })
        .detach();
        cx.background_spawn(async move {
            match result_receiver.await {
                Ok(result) => result.map_err(|error| anyhow!("{error:#}")),
                Err(Canceled) => Err(anyhow!("the index write was dropped")),
            }
        })
    }

    fn local_worktree_git_repos_changed(
        &mut self,
        worktree: Entity<Worktree>,
        changed_repos: &UpdatedGitRepositoriesSet,
        cx: &mut Context<Self>,
    ) {
        log::debug!("local worktree repos changed");
        debug_assert!(worktree.read(cx).is_local());

        for repository in self.repositories.values() {
            repository.update(cx, |repository, cx| {
                let repo_abs_path = &repository.work_directory_abs_path;
                if changed_repos.iter().any(|update| {
                    update.old_work_directory_abs_path.as_ref() == Some(repo_abs_path)
                        || update.new_work_directory_abs_path.as_ref() == Some(repo_abs_path)
                }) {
                    repository.reload_buffer_diff_bases(cx);
                }
            });
        }
    }

    pub fn repositories(&self) -> &HashMap<RepositoryId, Entity<Repository>> {
        &self.repositories
    }

    /// The label to show for each repository, disambiguated against every other
    /// repository in the workspace. See [`disambiguated_display_names`].
    pub fn display_names(&self, cx: &App) -> HashMap<RepositoryId, SharedString> {
        let path_style = self.worktree_store.read(cx).path_style();
        let (ids, work_directory_abs_paths): (Vec<_>, Vec<_>) = self
            .repositories
            .iter()
            .map(|(id, repository)| (*id, repository.read(cx).work_directory_abs_path.clone()))
            .unzip();
        ids.into_iter()
            .zip(disambiguated_display_names(
                &work_directory_abs_paths,
                path_style,
            ))
            .collect()
    }

    /// Returns the main repository working directory for the given worktree.
    /// For normal checkouts this equals the worktree's own path. For linked
    /// worktrees it points back to the main worktree, if one exists. Linked
    /// worktrees attached to a bare repository have no main worktree path.
    pub fn original_repo_path_for_worktree(
        &self,
        worktree_id: WorktreeId,
        cx: &App,
    ) -> Option<Arc<Path>> {
        self.active_repo_id
            .iter()
            .chain(self.worktree_ids.keys())
            .find(|repo_id| {
                self.worktree_ids
                    .get(repo_id)
                    .is_some_and(|ids| ids.contains(&worktree_id))
            })
            .and_then(|repo_id| self.repositories.get(repo_id))
            .and_then(|repo| {
                repo.read(cx)
                    .snapshot()
                    .main_worktree_abs_path()
                    .map(Arc::from)
            })
    }

    pub fn status_for_buffer_id(&self, buffer_id: BufferId, cx: &App) -> Option<FileStatus> {
        let (repo, path) = self.repository_and_path_for_buffer_id(buffer_id, cx)?;
        let status = repo.read(cx).snapshot.status_for_path(&path)?;
        Some(status.status)
    }

    pub fn repository_and_path_for_buffer_id(
        &self,
        buffer_id: BufferId,
        cx: &App,
    ) -> Option<(Entity<Repository>, RepoPath)> {
        let buffer = self.buffer_store.read(cx).get(buffer_id)?;
        let project_path = buffer.read(cx).project_path(cx)?;
        self.repository_and_path_for_project_path(&project_path, cx)
    }

    pub fn repository_and_path_for_project_path(
        &self,
        path: &ProjectPath,
        cx: &App,
    ) -> Option<(Entity<Repository>, RepoPath)> {
        let abs_path = self.worktree_store.read(cx).absolutize(path, cx)?;
        self.repositories
            .values()
            .filter_map(|repo| {
                let repo_path = repo.read(cx).abs_path_to_repo_path(&abs_path)?;
                Some((repo.clone(), repo_path))
            })
            .max_by_key(|(repo, _)| repo.read(cx).work_directory_abs_path.clone())
    }

    pub fn git_init(
        &self,
        path: Arc<Path>,
        fallback_branch_name: String,
        cx: &App,
    ) -> Task<Result<()>> {
        match &self.state {
            GitStoreState::Local { fs, .. } => {
                let fs = fs.clone();
                cx.background_executor()
                    .spawn(async move { fs.git_init(&path, fallback_branch_name).await })
            }
            GitStoreState::Remote {
                upstream_client,
                upstream_project_id: project_id,
                ..
            } => {
                let client = upstream_client.clone();
                let project_id = *project_id;
                cx.background_executor().spawn(async move {
                    client
                        .request(proto::GitInit {
                            project_id: project_id,
                            abs_path: path.to_string_lossy().into_owned(),
                            fallback_branch_name,
                        })
                        .await?;
                    Ok(())
                })
            }
        }
    }

    pub fn git_clone(
        &self,
        repo: String,
        path: impl Into<Arc<std::path::Path>>,
        cx: &App,
    ) -> Task<Result<()>> {
        let path = path.into();
        match &self.state {
            GitStoreState::Local { fs, .. } => {
                let fs = fs.clone();
                cx.background_executor()
                    .spawn(async move { fs.git_clone(&path, &repo).await })
            }
            GitStoreState::Remote {
                upstream_client,
                upstream_project_id,
                ..
            } => {
                if upstream_client.is_via_collab() {
                    return Task::ready(Err(anyhow!(
                        "Git Clone isn't supported for project guests"
                    )));
                }
                let request = upstream_client.request(proto::GitClone {
                    project_id: *upstream_project_id,
                    abs_path: path.to_string_lossy().into_owned(),
                    remote_repo: repo,
                });

                cx.background_spawn(async move {
                    let result = request.await?;

                    match result.success {
                        true => Ok(()),
                        false => Err(anyhow!("Git Clone failed")),
                    }
                })
            }
        }
    }

    pub fn git_config(&self, path: Arc<Path>, args: Vec<String>, cx: &App) -> Task<Result<String>> {
        match &self.state {
            GitStoreState::Local { fs, .. } => {
                let fs = fs.clone();
                cx.background_executor()
                    .spawn(async move { fs.git_config(&path, args).await })
            }
            GitStoreState::Remote {
                upstream_client, ..
            } => {
                // Prevent running git config commands for collab.
                if upstream_client.is_via_collab() {
                    return Task::ready(Err(anyhow!(
                        "Git Config isn't support for project guests"
                    )));
                }

                // TODO: Implement this for remote repositories.
                Task::ready(Err(anyhow!(
                    "Git Config isn't yet supported for remote projects"
                )))
            }
        }
    }

    async fn handle_update_repository(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::UpdateRepository>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, cx| {
            let path_style = this.worktree_store.read(cx).path_style();
            let mut update = envelope.payload;

            let id = RepositoryId::from_proto(update.id);
            let client = this.upstream_client().context("no upstream client")?;
            let is_new = !this.repositories.contains_key(&id);

            let repository_dir_abs_path: Option<Arc<Path>> = update
                .repository_dir_abs_path
                .as_deref()
                .map(|p| Path::new(p).into());
            let common_dir_abs_path: Option<Arc<Path>> = update
                .common_dir_abs_path
                .as_deref()
                .map(|p| Path::new(p).into());

            let mut repo_subscription = None;
            let object_read_limiter = this.object_read_limiter.clone();
            let repo = this.repositories.entry(id).or_insert_with(|| {
                let git_store = cx.weak_entity();
                let repo = cx.new(|cx| {
                    Repository::remote(
                        id,
                        Path::new(&update.abs_path).into(),
                        repository_dir_abs_path.clone(),
                        common_dir_abs_path.clone(),
                        path_style,
                        ProjectId(update.project_id),
                        client,
                        git_store,
                        object_read_limiter,
                        cx,
                    )
                });
                repo_subscription = Some(cx.subscribe(&repo, Self::on_repository_event));
                cx.emit(GitStoreEvent::RepositoryAdded);
                repo
            });
            this._subscriptions.extend(repo_subscription);

            repo.update(cx, {
                let update = update.clone();
                |repo, cx| repo.apply_remote_update(update, cx)
            })?;

            if is_new {
                this.refresh_diff_base_for_repo(id, cx);
            }

            this.active_repo_id.get_or_insert_with(|| {
                cx.emit(GitStoreEvent::ActiveRepositoryChanged(Some(id)));
                id
            });

            if let Some((client, project_id)) = this.downstream_client() {
                update.project_id = project_id.to_proto();
                client.send(update).log_err();
            }
            Ok(())
        })
    }

    async fn handle_remove_repository(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RemoveRepository>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        this.update(&mut cx, |this, cx| {
            let mut update = envelope.payload;
            let id = RepositoryId::from_proto(update.id);
            this.display_diffs.remove(&id);
            this.repositories.remove(&id);
            if let Some((client, project_id)) = this.downstream_client() {
                update.project_id = project_id.to_proto();
                client.send(update).log_err();
            }
            if this.active_repo_id == Some(id) {
                this.active_repo_id = this.repositories.keys().next().copied();
                cx.emit(GitStoreEvent::ActiveRepositoryChanged(this.active_repo_id));
            }
            cx.emit(GitStoreEvent::RepositoryRemoved(id));
        });
        Ok(())
    }

    async fn handle_git_init(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitInit>,
        cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let path: Arc<Path> = PathBuf::from(envelope.payload.abs_path).into();
        let name = envelope.payload.fallback_branch_name;
        cx.update(|cx| this.read(cx).git_init(path, name, cx))
            .await?;

        Ok(proto::Ack {})
    }

    async fn handle_git_clone(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitClone>,
        cx: AsyncApp,
    ) -> Result<proto::GitCloneResponse> {
        let path: Arc<Path> = PathBuf::from(envelope.payload.abs_path).into();
        let repo_name = envelope.payload.remote_repo;
        let result = cx
            .update(|cx| this.read(cx).git_clone(repo_name, path, cx))
            .await;

        Ok(proto::GitCloneResponse {
            success: result.is_ok(),
        })
    }

    async fn handle_fetch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Fetch>,
        mut cx: AsyncApp,
    ) -> Result<proto::RemoteMessageResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let fetch_options =
            FetchOptions::from_proto(envelope.payload.remote, envelope.payload.unshallow);
        let askpass_id = envelope.payload.askpass_id;

        let askpass = make_remote_delegate(
            this,
            envelope.payload.project_id,
            repository_id,
            askpass_id,
            &mut cx,
        );

        let remote_output = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.fetch(fetch_options, Some(askpass), cx)
            })
            .await??;

        Ok(proto::RemoteMessageResponse {
            stdout: remote_output.stdout,
            stderr: remote_output.stderr,
        })
    }

    async fn handle_push(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Push>,
        mut cx: AsyncApp,
    ) -> Result<proto::RemoteMessageResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let askpass_id = envelope.payload.askpass_id;
        let askpass = make_remote_delegate(
            this,
            envelope.payload.project_id,
            repository_id,
            askpass_id,
            &mut cx,
        );

        let options = envelope
            .payload
            .options
            .as_ref()
            .map(|_| match envelope.payload.options() {
                proto::push::PushOptions::SetUpstream => git::repository::PushOptions::SetUpstream,
                proto::push::PushOptions::Force => git::repository::PushOptions::Force,
            });

        let branch_name = envelope.payload.branch_name.into();
        let remote_branch_name = envelope.payload.remote_branch_name.into();
        let remote_name = envelope.payload.remote_name.into();

        let remote_output = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.push(
                    branch_name,
                    remote_branch_name,
                    remote_name,
                    options,
                    askpass,
                    cx,
                )
            })
            .await??;
        Ok(proto::RemoteMessageResponse {
            stdout: remote_output.stdout,
            stderr: remote_output.stderr,
        })
    }

    async fn handle_pull(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Pull>,
        mut cx: AsyncApp,
    ) -> Result<proto::RemoteMessageResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let askpass_id = envelope.payload.askpass_id;
        let askpass = make_remote_delegate(
            this,
            envelope.payload.project_id,
            repository_id,
            askpass_id,
            &mut cx,
        );

        let branch_name = envelope.payload.branch_name.map(|name| name.into());
        let remote_name = envelope.payload.remote_name.into();
        let rebase = envelope.payload.rebase;

        let remote_message = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.pull(branch_name, remote_name, rebase, askpass, cx)
            })
            .await??;

        Ok(proto::RemoteMessageResponse {
            stdout: remote_message.stdout,
            stderr: remote_message.stderr,
        })
    }

    async fn handle_stage(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Stage>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let entries = envelope
            .payload
            .paths
            .into_iter()
            .map(|path| RepoPath::new(&path))
            .collect::<Result<Vec<_>>>()?;

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.stage_entries(entries, cx)
            })
            .await?;
        Ok(proto::Ack {})
    }

    async fn handle_unstage(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Unstage>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let entries = envelope
            .payload
            .paths
            .into_iter()
            .map(|path| RepoPath::new(&path))
            .collect::<Result<Vec<_>>>()?;

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.unstage_entries(entries, cx)
            })
            .await?;

        Ok(proto::Ack {})
    }

    async fn handle_stash(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Stash>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let message = envelope.payload.message;

        if envelope.payload.staged.unwrap_or(false) {
            repository_handle
                .update(&mut cx, |repository_handle, cx| {
                    repository_handle.stash_staged(message, cx)
                })
                .await?;
            return Ok(proto::Ack {});
        }

        let entries = envelope
            .payload
            .paths
            .into_iter()
            .map(|path| RepoPath::new(&path))
            .collect::<Result<Vec<_>>>()?;

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.stash_entries(entries, message, cx)
            })
            .await?;

        Ok(proto::Ack {})
    }

    async fn handle_stash_pop(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::StashPop>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let stash_index = envelope.payload.stash_index.map(|i| i as usize);

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.stash_pop(stash_index, cx)
            })
            .await?;

        Ok(proto::Ack {})
    }

    async fn handle_stash_apply(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::StashApply>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let stash_index = envelope.payload.stash_index.map(|i| i as usize);

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.stash_apply(stash_index, cx)
            })
            .await?;

        Ok(proto::Ack {})
    }

    async fn handle_stash_drop(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::StashDrop>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let stash_index = envelope.payload.stash_index.map(|i| i as usize);

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.stash_drop(stash_index, cx)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_set_index_text(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SetIndexText>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let repo_path = RepoPath::from_proto(&envelope.payload.path)?;

        let (encoding, has_bom) = cx.update(|cx| {
            repository_handle
                .read(cx)
                .repo_path_to_project_path(&repo_path, cx)
                .and_then(|project_path| {
                    this.read(cx)
                        .buffer_store
                        .read(cx)
                        .get_by_path(&project_path)
                })
                .map(|buffer| {
                    let buffer = buffer.read(cx);
                    (buffer.encoding(), buffer.has_bom())
                })
                .unwrap_or((encoding_rs::UTF_8, false))
        });

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.spawn_set_index_text_job(
                    repo_path,
                    envelope.payload.text,
                    encoding,
                    has_bom,
                    None,
                    cx,
                )
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_run_hook(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::RunGitHook>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let hook = RunHook::from_proto(envelope.payload.hook).context("invalid hook")?;
        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.run_hook(hook, cx)
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_commit(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::Commit>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let askpass_id = envelope.payload.askpass_id;

        let askpass = make_remote_delegate(
            this,
            envelope.payload.project_id,
            repository_id,
            askpass_id,
            &mut cx,
        );

        let message = SharedString::from(envelope.payload.message);
        let name = envelope.payload.name.map(SharedString::from);
        let email = envelope.payload.email.map(SharedString::from);
        let options = envelope.payload.options.unwrap_or_default();

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.commit(
                    message,
                    name.zip(email),
                    CommitOptions {
                        amend: options.amend,
                        signoff: options.signoff,
                        allow_empty: options.allow_empty,
                        no_verify: options.no_verify,
                    },
                    askpass,
                    cx,
                )
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_get_remotes(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetRemotes>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetRemotesResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let branch_name = envelope.payload.branch_name;
        let is_push = envelope.payload.is_push;

        let remotes = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.get_remotes(branch_name, is_push)
            })
            .await??;
        let remote_urls = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.remote_urls()
            })
            .await??;

        Ok(proto::GetRemotesResponse {
            remotes: remotes
                .into_iter()
                .map(|remotes| proto::get_remotes_response::Remote {
                    name: remotes.name.to_string(),
                    url: remote_urls.get(remotes.name.as_ref()).cloned(),
                })
                .collect::<Vec<_>>(),
        })
    }

    async fn handle_get_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitGetWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitWorktreesResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let worktrees = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.worktrees()
            })
            .await??;

        Ok(proto::GitWorktreesResponse {
            worktrees: worktrees
                .into_iter()
                .map(|worktree| worktree_to_proto(&worktree))
                .collect::<Vec<_>>(),
        })
    }

    async fn handle_create_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitCreateWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let directory = PathBuf::from(envelope.payload.directory);
        let name = envelope.payload.name;
        let commit = envelope.payload.commit;
        let use_existing_branch = envelope.payload.use_existing_branch;
        let target = if name.is_empty() {
            CreateWorktreeTarget::Detached { base_sha: commit }
        } else if use_existing_branch {
            CreateWorktreeTarget::ExistingBranch { branch_name: name }
        } else {
            CreateWorktreeTarget::NewBranch {
                branch_name: name,
                base_sha: commit,
            }
        };

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.create_worktree(target, directory)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_remove_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRemoveWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let path = PathBuf::from(envelope.payload.path);
        let force = envelope.payload.force;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.remove_worktree(path, force)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_rename_worktree(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRenameWorktree>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let old_path = PathBuf::from(envelope.payload.old_path);
        let new_path = PathBuf::from(envelope.payload.new_path);

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.rename_worktree(old_path, new_path)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_worktree_created_at(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitWorktreeCreatedAt>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitWorktreeCreatedAtResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let worktree_path = PathBuf::from(envelope.payload.worktree_path);

        let created_at = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.worktree_created_at(worktree_path)
            })
            .await??;

        Ok(proto::GitWorktreeCreatedAtResponse {
            created_at: created_at.map(Into::into),
        })
    }

    async fn handle_get_head_sha(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitGetHeadSha>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitGetHeadShaResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let head_sha = repository_handle
            .update(&mut cx, |repository_handle, _| repository_handle.head_sha())
            .await??;

        Ok(proto::GitGetHeadShaResponse { sha: head_sha })
    }

    async fn handle_get_commit_data(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetCommitData>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetCommitDataResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let shas: Vec<Oid> = envelope
            .payload
            .shas
            .iter()
            .filter_map(|s| Oid::from_str(s).ok())
            .collect();

        let mut commits = Vec::with_capacity(shas.len());
        let mut receivers = Vec::new();

        repository_handle.update(&mut cx, |repository, cx| {
            for &sha in &shas {
                match repository.fetch_commit_data(sha, true, cx) {
                    CommitDataState::Loaded(data) => {
                        commits.push(commit_data_to_proto(data));
                    }
                    CommitDataState::Loading(Some(shared)) => {
                        receivers.push(shared.clone());
                    }
                    CommitDataState::Loading(None) => {
                        // todo(git_graph) this could happen if the request fails, we should encode an error case
                        debug_panic!(
                            "This should never happen since we passed true into fetch commit data"
                        );
                    }
                }
            }
        });

        let results = future::join_all(receivers).await;

        commits.extend(
            results
                .into_iter()
                .filter_map(|result| result.ok())
                .map(|data| commit_data_to_proto(&data)),
        );

        Ok(proto::GetCommitDataResponse { commits })
    }

    async fn handle_get_initial_graph_data(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetInitialGraphData>,
        mut cx: AsyncApp,
    ) -> Result<impl Stream<Item = Result<proto::GetInitialGraphDataResponse>>> {
        const CHUNK_SIZE: usize = git::repository::GRAPH_CHUNK_SIZE;
        let payload = envelope.payload;

        let repository_id = RepositoryId::from_proto(payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let log_order = log_order_from_proto(payload.log_order());
        let log_source = log_source_from_proto(
            payload
                .log_source
                .context("missing initial graph data log source")?,
        )?;

        let (subscriber_sender, subscriber_receiver) = async_channel::unbounded();
        let (cached_commits, error, is_loading) =
            repository_handle.update(&mut cx, |repository, cx| {
                let response =
                    repository.graph_data(log_source.clone(), log_order, 0..usize::MAX, cx);
                let cached_commits = response.commits.to_vec();
                let error = response.error.clone();
                let is_loading = response.is_loading;

                if is_loading {
                    if let Some(graph_data) = repository
                        .initial_graph_data
                        .get_mut(&(log_source.clone(), log_order))
                    {
                        graph_data.subscribers.push(subscriber_sender);
                    }
                }

                (cached_commits, error, is_loading)
            });

        let (mut response_tx, response_rx) = mpsc::unbounded();
        cx.background_spawn(async move {
            if let Some(error) = error {
                if response_tx
                    .send(Err(anyhow!(error.to_string())))
                    .await
                    .is_err()
                {
                    return;
                }
                return;
            }

            for commits in cached_commits.chunks(CHUNK_SIZE) {
                let response = proto::GetInitialGraphDataResponse {
                    commits: commits
                        .iter()
                        .map(|commit| initial_graph_commit_to_proto(commit))
                        .collect(),
                };
                if response_tx.send(Ok(response)).await.is_err() {
                    return;
                }
            }

            if !is_loading {
                return;
            }

            while let Ok(chunk_result) = subscriber_receiver.recv().await {
                let commits = match chunk_result {
                    Ok(commits) => commits,
                    Err(error) => {
                        response_tx
                            .send(Err(anyhow!(error.to_string())))
                            .await
                            .context("Failed to send error")
                            .log_err();
                        return;
                    }
                };

                for commits in commits.chunks(CHUNK_SIZE) {
                    let response = proto::GetInitialGraphDataResponse {
                        commits: commits
                            .iter()
                            .map(|commit| initial_graph_commit_to_proto(commit))
                            .collect(),
                    };
                    if response_tx.send(Ok(response)).await.is_err() {
                        return;
                    }
                }
            }
        })
        .detach();

        Ok(response_rx)
    }

    async fn handle_search_commits(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::SearchCommits>,
        mut cx: AsyncApp,
    ) -> Result<impl Stream<Item = Result<proto::SearchCommitsResponse>>> {
        const CHUNK_SIZE: usize = 100;

        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let log_source = log_source_from_proto(
            envelope
                .payload
                .log_source
                .context("missing search commit log source")?,
        )?;
        let search_args = SearchCommitArgs {
            query: SharedString::from(envelope.payload.query),
            case_sensitive: envelope.payload.case_sensitive,
        };

        let (request_tx, request_rx) = async_channel::unbounded();
        repository_handle.update(&mut cx, |repository, cx| {
            repository.search_commits(log_source, search_args, request_tx, cx);
        });

        let (mut response_tx, response_rx) = mpsc::unbounded();
        cx.background_spawn(async move {
            let mut shas = Vec::new();

            while let Ok(sha) = request_rx.recv().await {
                shas.push(sha.to_string());

                if shas.len() >= CHUNK_SIZE {
                    if response_tx
                        .send(Ok(proto::SearchCommitsResponse {
                            shas: mem::take(&mut shas),
                        }))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }

            if !shas.is_empty() {
                response_tx
                    .send(Ok(proto::SearchCommitsResponse { shas }))
                    .await
                    .ok();
            }
        })
        .detach();

        Ok(response_rx)
    }

    async fn handle_edit_ref(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitEditRef>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let ref_name = envelope.payload.ref_name;
        match envelope.payload.action {
            Some(proto::git_edit_ref::Action::CreateToCommit(sha)) => {
                repository_handle
                    .update(&mut cx, |repository_handle, _| {
                        repository_handle.create_ref(ref_name, sha)
                    })
                    .await??;
            }
            Some(proto::git_edit_ref::Action::UpdateToCommit(sha)) => {
                repository_handle
                    .update(&mut cx, |repository_handle, _| {
                        repository_handle.edit_ref(ref_name, Some(sha))
                    })
                    .await??;
            }
            Some(proto::git_edit_ref::Action::Delete(_)) => {
                repository_handle
                    .update(&mut cx, |repository_handle, _| {
                        repository_handle.edit_ref(ref_name, None)
                    })
                    .await??;
            }
            None => anyhow::bail!("GitEditRef missing action"),
        }

        Ok(proto::Ack {})
    }

    async fn handle_repair_worktrees(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRepairWorktrees>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.repair_worktrees()
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_get_branches(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitGetBranches>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitBranchesResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let branches_scan = repository_handle
            .update(&mut cx, |repository_handle, _| repository_handle.branches())
            .await??;

        Ok(proto::GitBranchesResponse {
            branches: branches_scan
                .branches
                .into_iter()
                .map(|branch| branch_to_proto(&branch))
                .collect::<Vec<_>>(),
            error: branches_scan.error.map(|error| error.to_string()),
        })
    }
    async fn handle_get_default_branch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetDefaultBranch>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetDefaultBranchResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let branch = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.default_branch(envelope.payload.include_remote_name)
            })
            .await??
            .map(Into::into);

        Ok(proto::GetDefaultBranchResponse { branch })
    }
    async fn handle_create_branch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitCreateBranch>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let branch_name = envelope.payload.branch_name;
        let base_branch = envelope.payload.base_branch;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.create_branch(branch_name, base_branch)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_change_branch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitChangeBranch>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let branch_name = envelope.payload.branch_name;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.change_branch(branch_name)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_rename_branch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRenameBranch>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let branch = envelope.payload.branch;
        let new_name = envelope.payload.new_name;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.rename_branch(branch, new_name)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_create_remote(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitCreateRemote>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let remote_name = envelope.payload.remote_name;
        let remote_url = envelope.payload.remote_url;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.create_remote(remote_name, remote_url)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_delete_branch(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitDeleteBranch>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let is_remote = envelope.payload.is_remote;
        let branch_name = envelope.payload.branch_name;
        let force = envelope.payload.force;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.delete_branch(is_remote, branch_name, force)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_remove_remote(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRemoveRemote>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let remote_name = envelope.payload.remote_name;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.remove_remote(remote_name)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_show(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitShow>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitCommitDetails> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let commit = envelope.payload.commit;
        let commit = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                if commit.parse::<Oid>().is_ok() {
                    repository_handle.show_commit(commit, cx)
                } else {
                    let show = repository_handle.show(commit);
                    cx.background_spawn(async move { show.await? })
                }
            })
            .await?;
        Ok(proto::GitCommitDetails {
            sha: commit.sha.into(),
            message: commit.message.into(),
            commit_timestamp: commit.commit_timestamp,
            author_email: commit.author_email.into(),
            author_name: commit.author_name.into(),
        })
    }

    async fn handle_create_archive_checkpoint(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitCreateArchiveCheckpoint>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitCreateArchiveCheckpointResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let (staged_commit_sha, unstaged_commit_sha) = repository_handle
            .update(&mut cx, |repository, _| {
                repository.create_archive_checkpoint()
            })
            .await??;

        Ok(proto::GitCreateArchiveCheckpointResponse {
            staged_commit_sha,
            unstaged_commit_sha,
        })
    }

    async fn handle_restore_archive_checkpoint(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitRestoreArchiveCheckpoint>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let staged_commit_sha = envelope.payload.staged_commit_sha;
        let unstaged_commit_sha = envelope.payload.unstaged_commit_sha;

        repository_handle
            .update(&mut cx, |repository, _| {
                repository.restore_archive_checkpoint(staged_commit_sha, unstaged_commit_sha)
            })
            .await??;

        Ok(proto::Ack {})
    }

    async fn handle_load_commit_diff(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::LoadCommitDiff>,
        mut cx: AsyncApp,
    ) -> Result<proto::LoadCommitDiffResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let commit_diff = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.load_commit_diff(
                    envelope.payload.commit,
                    envelope.payload.ignore_shallow_boundary,
                    cx,
                )
            })
            .await?;
        Ok(proto::LoadCommitDiffResponse {
            files: commit_diff
                .files
                .into_iter()
                .map(|file| proto::CommitFile {
                    path: file.path.as_unix_str().to_owned(),
                    old_text: file.old_text,
                    new_text: file.new_text,
                    is_binary: file.is_binary,
                })
                .collect(),
            is_shallow_boundary: commit_diff.is_shallow_boundary,
        })
    }

    async fn handle_reset(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitReset>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let mode = match envelope.payload.mode() {
            git_reset::ResetMode::Soft => ResetMode::Soft,
            git_reset::ResetMode::Mixed => ResetMode::Mixed,
        };

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.reset(envelope.payload.commit, mode, cx)
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_checkout_files(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitCheckoutFiles>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let paths = envelope
            .payload
            .paths
            .iter()
            .map(|s| RepoPath::from_proto(s))
            .collect::<Result<Vec<_>>>()?;
        let commit = Some(envelope.payload.commit.as_str()).filter(|commit| !commit.is_empty());

        repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.checkout_files(commit, paths, cx)
            })
            .await?;
        Ok(proto::Ack {})
    }

    async fn handle_add_path_to_gitignore(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitAddPathToGitignore>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let repo_path = RepoPath::from_proto(&envelope.payload.path)?;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.add_path_to_gitignore(&repo_path, envelope.payload.is_dir)
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_add_path_to_git_info_exclude(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitAddPathToGitInfoExclude>,
        mut cx: AsyncApp,
    ) -> Result<proto::Ack> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let repo_path = RepoPath::from_proto(&envelope.payload.path)?;

        repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.add_path_to_git_info_exclude(&repo_path, envelope.payload.is_dir)
            })
            .await??;
        Ok(proto::Ack {})
    }

    async fn handle_open_commit_message_buffer(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::OpenCommitMessageBuffer>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenBufferResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let buffer = repository
            .update(&mut cx, |repository, cx| {
                repository.open_commit_buffer(None, this.read(cx).buffer_store.clone(), cx)
            })
            .await?
            .context("opening the commit message buffer was canceled")?;

        let buffer_id = buffer.read_with(&cx, |buffer, _| buffer.remote_id());
        this.update(&mut cx, |this, cx| {
            this.buffer_store.update(cx, |buffer_store, cx| {
                buffer_store
                    .create_buffer_for_peer(
                        &buffer,
                        envelope.original_sender_id.unwrap_or(envelope.sender_id),
                        cx,
                    )
                    .detach_and_log_err(cx);
            })
        });

        Ok(proto::OpenBufferResponse {
            buffer_id: buffer_id.to_proto(),
        })
    }

    async fn handle_askpass(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::AskPassRequest>,
        mut cx: AsyncApp,
    ) -> Result<proto::AskPassResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let delegates = cx.update(|cx| repository.read(cx).askpass_delegates.clone());
        let response = request_remote_password(
            &delegates,
            envelope.payload.askpass_id,
            envelope.payload.prompt,
        )
        .await?;

        // In fact, we don't quite know what we're doing here, as we're sending askpass password unencrypted, but..
        Ok(proto::AskPassResponse {
            response: response.decrypt(IKnowWhatIAmDoingAndIHaveReadTheDocs)?,
        })
    }

    async fn handle_check_for_pushed_commits(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::CheckForPushedCommits>,
        mut cx: AsyncApp,
    ) -> Result<proto::CheckForPushedCommitsResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;

        let branches = repository_handle
            .update(&mut cx, |repository_handle, _| {
                repository_handle.check_for_pushed_commits()
            })
            .await??;
        Ok(proto::CheckForPushedCommitsResponse {
            pushed_to: branches
                .into_iter()
                .map(|commit| commit.to_string())
                .collect(),
        })
    }

    async fn handle_git_diff(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GitDiff>,
        mut cx: AsyncApp,
    ) -> Result<proto::GitDiffResponse> {
        let repository_id = RepositoryId::from_proto(envelope.payload.repository_id);
        let repository_handle = Self::repository_for_request(&this, repository_id, &mut cx)?;
        let diff_type = match envelope.payload.diff_type() {
            proto::git_diff::DiffType::HeadToIndex => DiffType::HeadToIndex,
            proto::git_diff::DiffType::HeadToWorktree => DiffType::HeadToWorktree,
            proto::git_diff::DiffType::MergeBase => {
                let base_ref = envelope
                    .payload
                    .merge_base_ref
                    .ok_or_else(|| anyhow!("merge_base_ref is required for MergeBase diff type"))?;
                DiffType::MergeBase {
                    base_ref: base_ref.into(),
                }
            }
        };

        let mut diff = repository_handle
            .update(&mut cx, |repository_handle, cx| {
                repository_handle.diff(diff_type, cx)
            })
            .await??;
        const ONE_MB: usize = 1_000_000;
        if diff.len() > ONE_MB {
            diff = diff.chars().take(ONE_MB).collect()
        }

        Ok(proto::GitDiffResponse { diff })
    }

    async fn handle_tree_diff(
        this: Entity<Self>,
        request: TypedEnvelope<proto::GetTreeDiff>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetTreeDiffResponse> {
        let repository_id = RepositoryId(request.payload.repository_id);
        let diff_type = if request.payload.includes_worktree {
            DiffTreeType::MergeBaseWithWorktree {
                base: request.payload.base.into(),
            }
        } else if request.payload.is_merge {
            DiffTreeType::MergeBase {
                base: request.payload.base.into(),
                head: request.payload.head.into(),
            }
        } else {
            DiffTreeType::Since {
                base: request.payload.base.into(),
                head: request.payload.head.into(),
            }
        };

        let diff = this
            .update(&mut cx, |this, cx| {
                let repository = this.repositories().get(&repository_id)?;
                Some(repository.update(cx, |repo, cx| repo.diff_tree(diff_type, cx)))
            })
            .context("missing repository")?
            .await??;

        Ok(proto::GetTreeDiffResponse {
            entries: diff
                .entries
                .into_iter()
                .map(|(path, status)| proto::TreeDiffStatus {
                    path: path.as_ref().as_unix_str().to_owned(),
                    status: match status {
                        TreeDiffStatus::Added {} => proto::tree_diff_status::Status::Added.into(),
                        TreeDiffStatus::Modified { .. } => {
                            proto::tree_diff_status::Status::Modified.into()
                        }
                        TreeDiffStatus::Deleted { .. } => {
                            proto::tree_diff_status::Status::Deleted.into()
                        }
                    },
                    oid: match status {
                        TreeDiffStatus::Deleted { old } | TreeDiffStatus::Modified { old } => {
                            Some(old.to_string())
                        }
                        TreeDiffStatus::Added => None,
                    },
                })
                .collect(),
        })
    }

    async fn handle_get_blob_content(
        this: Entity<Self>,
        request: TypedEnvelope<proto::GetBlobContent>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetBlobContentResponse> {
        let oid = git::Oid::from_str(&request.payload.oid)?;
        let repository_id = RepositoryId(request.payload.repository_id);
        let content = this
            .update(&mut cx, |this, cx| {
                let repository = this.repositories().get(&repository_id)?;
                Some(repository.update(cx, |repo, cx| repo.load_blob_content(oid, cx)))
            })
            .context("missing repository")?
            .await?;
        Ok(proto::GetBlobContentResponse { content })
    }

    async fn handle_load_commit_template(
        this: Entity<Self>,
        request: TypedEnvelope<proto::LoadCommitTemplate>,
        mut cx: AsyncApp,
    ) -> Result<proto::LoadCommitTemplateResponse> {
        let repository_id = RepositoryId(request.payload.repository_id);
        let rx = this
            .update(&mut cx, |this, cx| {
                let repository = this.repositories().get(&repository_id)?;
                Some(repository.update(cx, |repo, _| repo.load_commit_template_text()))
            })
            .context("missing repository")?;
        let template = rx.await.unwrap_or(Ok(None))?;
        Ok(proto::LoadCommitTemplateResponse {
            template: template.map(|t| t.template),
        })
    }

    async fn handle_open_unstaged_diff(
        this: Entity<Self>,
        request: TypedEnvelope<proto::OpenUnstagedDiff>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenUnstagedDiffResponse> {
        let buffer_id = BufferId::new(request.payload.buffer_id)?;
        let diff = this
            .update(&mut cx, |this, cx| {
                let buffer = this.buffer_store.read(cx).get(buffer_id)?;
                Some(this.open_unstaged_diff(buffer, cx))
            })
            .context("missing buffer")?
            .await?;
        this.update(&mut cx, |this, _| {
            let shared_diffs = this
                .shared_diffs
                .entry(request.original_sender_id.unwrap_or(request.sender_id))
                .or_default();
            shared_diffs.entry(buffer_id).or_default().unstaged = Some(diff.clone());
        });
        let staged_text = diff.read_with(&cx, |diff, cx| diff.base_text_string(cx));
        Ok(proto::OpenUnstagedDiffResponse { staged_text })
    }

    async fn handle_open_uncommitted_diff(
        this: Entity<Self>,
        request: TypedEnvelope<proto::OpenUncommittedDiff>,
        mut cx: AsyncApp,
    ) -> Result<proto::OpenUncommittedDiffResponse> {
        let buffer_id = BufferId::new(request.payload.buffer_id)?;
        let diff = this
            .update(&mut cx, |this, cx| {
                let buffer = this.buffer_store.read(cx).get(buffer_id)?;
                Some(this.open_uncommitted_diff(buffer, cx))
            })
            .context("missing buffer")?
            .await?;
        this.update(&mut cx, |this, _| {
            let shared_diffs = this
                .shared_diffs
                .entry(request.original_sender_id.unwrap_or(request.sender_id))
                .or_default();
            shared_diffs.entry(buffer_id).or_default().uncommitted = Some(diff.clone());
        });
        this.read_with(&cx, |this, cx| {
            use proto::open_uncommitted_diff_response::Mode;

            let diff_state = this.diffs.get(&buffer_id).context("missing diff state")?;
            let diff_state = diff_state.read(cx);
            let index_matches_head = diff_state.index_matches_head();
            let index_text = diff_state.index_text.clone();
            let head_text = diff_state.head_text.clone();

            let response = if index_matches_head {
                proto::OpenUncommittedDiffResponse {
                    committed_text: head_text.map(|head| head.to_string()),
                    staged_text: None,
                    mode: Mode::IndexMatchesHead.into(),
                }
            } else {
                proto::OpenUncommittedDiffResponse {
                    committed_text: head_text.map(|head| head.to_string()),
                    staged_text: index_text.map(|index| index.to_string()),
                    mode: Mode::IndexAndHead.into(),
                }
            };
            anyhow::Ok(response)
        })
    }

    async fn handle_update_diff_bases(
        this: Entity<Self>,
        request: TypedEnvelope<proto::UpdateDiffBases>,
        mut cx: AsyncApp,
    ) -> Result<()> {
        let buffer_id = BufferId::new(request.payload.buffer_id)?;
        this.update(&mut cx, |this, cx| {
            if let Some(diff_state) = this.diffs.get_mut(&buffer_id)
                && let Some(buffer) = this.buffer_store.read(cx).get(buffer_id)
            {
                let buffer = buffer.read(cx).text_snapshot();
                diff_state.update(cx, |diff_state, cx| {
                    diff_state.handle_base_texts_updated(buffer, request.payload, cx);
                })
            }
        });
        Ok(())
    }

    async fn handle_blame_buffer(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::BlameBuffer>,
        mut cx: AsyncApp,
    ) -> Result<proto::BlameBufferResponse> {
        let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
        let version = deserialize_version(&envelope.payload.version);
        let buffer = this.read_with(&cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        buffer
            .update(&mut cx, |buffer, _| {
                buffer.wait_for_version(version.clone())
            })
            .await?;
        let blame = this
            .update(&mut cx, |this, cx| {
                this.blame_buffer(&buffer, Some(version), cx)
            })
            .await?;
        Ok(serialize_blame_buffer_response(blame))
    }

    async fn handle_blame_buffer_at_revision(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::BlameBufferAtRevision>,
        mut cx: AsyncApp,
    ) -> Result<proto::BlameBufferAtRevisionResponse> {
        let repository_id = RepositoryId(envelope.payload.repository_id);
        let path = RepoPath::from_proto(&envelope.payload.path)?;
        let revision = envelope
            .payload
            .revision
            .parse::<git::Oid>()
            .with_context(|| format!("invalid revision {:?}", envelope.payload.revision))?;
        let (content, blame) = this
            .update(&mut cx, |this, cx| {
                let repository = this.repositories().get(&repository_id)?;
                Some(repository.update(cx, |repository, cx| {
                    repository.blame_buffer_at_revision(path, revision, cx)
                }))
            })
            .context("missing repository")?
            .await?;
        Ok(proto::BlameBufferAtRevisionResponse {
            content,
            entries: blame
                .entries
                .into_iter()
                .map(serialize_blame_entry)
                .collect(),
            messages: serialize_commit_messages(blame.messages),
            tag_names: serialize_commit_tag_names(blame.tag_names),
        })
    }

    async fn handle_get_permalink_to_line(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetPermalinkToLine>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetPermalinkToLineResponse> {
        let buffer_id = BufferId::new(envelope.payload.buffer_id)?;
        let selection = {
            let selection = envelope
                .payload
                .selection
                .context("no selection to get permalink for defined")?;
            selection.start as u32..selection.end as u32
        };
        let buffer = this.read_with(&cx, |this, cx| {
            this.buffer_store.read(cx).get_existing(buffer_id)
        })?;
        let permalink = this
            .update(&mut cx, |this, cx| {
                this.get_permalink_to_line(&buffer, selection, cx)
            })
            .await?;

        Ok(proto::GetPermalinkToLineResponse {
            permalink: permalink.to_string(),
        })
    }

    async fn handle_get_file_permalink(
        this: Entity<Self>,
        envelope: TypedEnvelope<proto::GetFilePermalink>,
        mut cx: AsyncApp,
    ) -> Result<proto::GetFilePermalinkResponse> {
        let path = envelope
            .payload
            .path
            .context("GetFilePermalink requires a path")?;
        let path = ProjectPath::from_proto(path).context("invalid file permalink path")?;
        let permalink = this
            .update(&mut cx, |this, cx| this.get_file_permalink(&path, cx))
            .await?;

        Ok(proto::GetFilePermalinkResponse {
            permalink: permalink.to_string(),
        })
    }

    fn repository_for_request(
        this: &Entity<Self>,
        id: RepositoryId,
        cx: &mut AsyncApp,
    ) -> Result<Entity<Repository>> {
        this.read_with(cx, |this, _| {
            this.repositories
                .get(&id)
                .context("missing repository handle")
                .cloned()
        })
    }

    pub fn repo_snapshots(&self, cx: &App) -> HashMap<RepositoryId, RepositorySnapshot> {
        self.repositories
            .iter()
            .map(|(id, repo)| (*id, repo.read(cx).snapshot.clone()))
            .collect()
    }

    pub fn display_repo_snapshots(&self, cx: &App) -> HashMap<RepositoryId, RepositorySnapshot> {
        let mut snapshots = self.repo_snapshots(cx);
        if self.diff_base == GitDiffBaseSetting::Head {
            return snapshots;
        }
        for (id, snapshot) in &mut snapshots {
            if let Some(statuses) = self
                .display_diffs
                .get(id)
                .and_then(|state| state.buffers.as_ref())
                .and_then(|(buffers, _)| buffers.read(cx).statuses_by_path())
            {
                snapshot.statuses_by_path = statuses;
            }
        }
        snapshots
    }

    pub fn diff_base(&self) -> GitDiffBaseSetting {
        self.diff_base
    }

    fn set_diff_base(&mut self, setting: GitDiffBaseSetting, cx: &mut Context<Self>) {
        if self.diff_base == setting {
            return;
        }
        self.diff_base = setting;
        self.display_diffs.clear();
        if setting == GitDiffBaseSetting::DefaultBranch {
            let repo_ids = self.repositories.keys().copied().collect::<Vec<_>>();
            for repo_id in repo_ids {
                self.refresh_diff_base_for_repo(repo_id, cx);
            }
        }
        cx.emit(GitStoreEvent::DiffBaseChanged(None));
    }

    pub fn display_status_for_buffer_id(
        &self,
        buffer_id: BufferId,
        cx: &App,
    ) -> Option<FileStatus> {
        let (repo, repo_path) = self.repository_and_path_for_buffer_id(buffer_id, cx)?;
        self.display_status(&repo, &repo_path, cx)
    }

    pub fn display_status_for_project_path(
        &self,
        project_path: &ProjectPath,
        cx: &App,
    ) -> Option<FileStatus> {
        let (repo, repo_path) = self.repository_and_path_for_project_path(project_path, cx)?;
        self.display_status(&repo, &repo_path, cx)
    }

    fn display_status(
        &self,
        repo: &Entity<Repository>,
        repo_path: &RepoPath,
        cx: &App,
    ) -> Option<FileStatus> {
        if self.diff_base == GitDiffBaseSetting::DefaultBranch
            && let Some((buffers, _)) = self
                .display_diffs
                .get(&repo.read(cx).id)
                .and_then(|state| state.buffers.as_ref())
        {
            return buffers.read(cx).status_for_path(repo_path, cx);
        }
        repo.read(cx)
            .status_for_path(repo_path)
            .map(|entry| entry.status)
    }

    pub fn display_diff_for_repo(
        &self,
        repo_id: RepositoryId,
    ) -> Option<Entity<diff_buffer_list::DiffBufferList>> {
        let (buffers, _) = self.display_diffs.get(&repo_id)?.buffers.as_ref()?;
        Some(buffers.clone())
    }

    pub fn ensure_display_diff(
        &mut self,
        repo: Entity<Repository>,
        resolved_ref: SharedString,
        cx: &mut Context<Self>,
    ) -> Entity<diff_buffer_list::DiffBufferList> {
        let repo_id = repo.read(cx).id;
        if let Some((buffers, _)) = self
            .display_diffs
            .get(&repo_id)
            .and_then(|state| state.buffers.as_ref())
        {
            let buffers = buffers.clone();
            buffers.update(cx, |buffers, cx| {
                buffers.set_diff_base(
                    diff_buffer_list::DiffBase::Merge {
                        base_ref: resolved_ref,
                    },
                    cx,
                )
            });
            return buffers;
        }

        let git_store = cx.entity();
        let buffers = cx.new(|cx| {
            diff_buffer_list::DiffBufferList::new(
                diff_buffer_list::DiffBase::Merge {
                    base_ref: resolved_ref,
                },
                git_store,
                Some(repo),
                cx,
            )
        });
        let subscription = cx.subscribe(&buffers, move |_, _, event, cx| {
            if matches!(event, diff_buffer_list::BranchDiffEvent::FileListChanged) {
                cx.emit(GitStoreEvent::DiffBaseChanged(Some(repo_id)));
            }
        });
        self.display_diffs.entry(repo_id).or_default().buffers =
            Some((buffers.clone(), subscription));
        buffers
    }

    fn refresh_diff_base_for_repo(&mut self, repo_id: RepositoryId, cx: &mut Context<Self>) {
        if self.diff_base == GitDiffBaseSetting::Head {
            return;
        }
        let Some(repo) = self.repositories.get(&repo_id).cloned() else {
            return;
        };

        let task = cx.spawn(async move |this, cx| {
            let result: Result<Option<SharedString>> =
                async { repo.update(cx, |repo, _| repo.default_branch(true)).await? }.await;
            this.update(cx, |this, cx| {
                let Some(state) = this.display_diffs.get_mut(&repo_id) else {
                    return;
                };
                state.refresh.take();
                match result.as_ref() {
                    Ok(Some(resolved_ref)) => {
                        this.ensure_display_diff(repo, resolved_ref.clone(), cx);
                        cx.emit(GitStoreEvent::DiffBaseChanged(Some(repo_id)));
                    }
                    Ok(None) => {
                        if state.buffers.take().is_some() {
                            cx.emit(GitStoreEvent::DiffBaseChanged(Some(repo_id)));
                        }
                    }
                    Err(_) => {}
                }
            })
            .log_err();
            result.log_err();
        });
        self.display_diffs.entry(repo_id).or_default().refresh = Some(task);
    }

    fn coalesce_repo_paths(mut paths: Vec<RepoPath>) -> Vec<RepoPath> {
        paths.sort();

        let mut coalesced = Vec::with_capacity(paths.len());
        for path in paths {
            if coalesced
                .last()
                .is_some_and(|ancestor: &RepoPath| path.starts_with(ancestor))
            {
                continue;
            }
            coalesced.push(path);
        }

        coalesced
    }

    fn limit_repo_paths(paths: Vec<RepoPath>) -> Vec<RepoPath> {
        if paths.len() > MAX_SCOPED_STATUS_PATHS {
            vec![RepoPath::from_rel_path(RelPath::empty())]
        } else {
            paths
        }
    }

    fn process_updated_entries(
        &self,
        worktree: &Entity<Worktree>,
        updated_entries: &[(Arc<RelPath>, ProjectEntryId, PathChange)],
        cx: &mut App,
    ) -> Task<HashMap<Entity<Repository>, Vec<RepoPath>>> {
        let path_style = worktree.read(cx).path_style();
        let mut repo_paths = self
            .repositories
            .values()
            .map(|repo| (repo.read(cx).work_directory_abs_path.clone(), repo.clone()))
            .collect::<Vec<_>>();
        let mut entries: Vec<_> = updated_entries
            .iter()
            .map(|(path, _, _)| path.clone())
            .collect();
        entries.sort();
        let worktree = worktree.read(cx);

        let entries = entries
            .into_iter()
            .map(|path| worktree.absolutize(&path))
            .collect::<Arc<[_]>>();

        let executor = cx.background_executor().clone();
        cx.background_executor().spawn(async move {
            repo_paths.sort_by(|lhs, rhs| lhs.0.cmp(&rhs.0));
            let mut paths_by_git_repo = HashMap::<_, Vec<_>>::default();
            let mut tasks = FuturesOrdered::new();
            for (repo_path, repo) in repo_paths.into_iter().rev() {
                let entries = entries.clone();
                let task = executor.spawn(async move {
                    // Find all repository paths that belong to this repo
                    let mut ix = entries.partition_point(|path| path < &*repo_path);
                    if ix == entries.len() {
                        return None;
                    };

                    let mut paths = Vec::new();
                    // All paths prefixed by a given repo will constitute a continuous range.
                    while let Some(path) = entries.get(ix)
                        && let Some(repo_path) = RepositorySnapshot::abs_path_to_repo_path_inner(
                            &repo_path, path, path_style,
                        )
                    {
                        paths.push((repo_path, ix));
                        ix += 1;
                    }
                    if paths.is_empty() {
                        None
                    } else {
                        Some((repo, paths))
                    }
                });
                tasks.push_back(task);
            }

            // Now, let's filter out the "duplicate" entries that were processed by multiple distinct repos.
            let mut path_was_used = vec![false; entries.len()];
            let tasks = tasks.collect::<Vec<_>>().await;
            // Process tasks from the back: iterating backwards allows us to see more-specific paths first.
            // We always want to assign a path to it's innermost repository.
            for t in tasks {
                let Some((repo, paths)) = t else {
                    continue;
                };
                let entry = paths_by_git_repo.entry(repo).or_default();
                for (repo_path, ix) in paths {
                    if path_was_used[ix] {
                        continue;
                    }
                    path_was_used[ix] = true;
                    entry.push(repo_path);
                }
            }

            for paths in paths_by_git_repo.values_mut() {
                *paths = Self::coalesce_repo_paths(mem::take(paths));
            }

            paths_by_git_repo
        })
    }
}

impl BufferGitState {
    fn new(_git_store: WeakEntity<GitStore>, cx: &mut Context<Self>) -> Self {
        let initial_settings = cx
            .has_global::<SettingsStore>()
            .then(|| LanguageSettings::resolve(None, None, cx));
        let (last_whitespace_diff_mode, last_word_diff_enabled) = initial_settings
            .map(|settings| (settings.whitespace_diff_mode, settings.word_diff_enabled))
            .unwrap_or((WhitespaceDiffMode::None, true));
        Self {
            unstaged_diff: Default::default(),
            staged_diff: Default::default(),
            uncommitted_diff: Default::default(),
            oid_diffs: Default::default(),
            recalculate_diff_task: Default::default(),
            language: Default::default(),
            language_registry: Default::default(),
            recalculating_tx: postage::watch::channel_with(false).0,
            hunk_staging_operation_count: 0,
            hunk_staging_operation_count_as_of_write: 0,
            latest_index_write: None,
            head_text: Default::default(),
            index_text: Default::default(),
            pending_index_edits: Some(Vec::new()),
            oid_texts: Default::default(),
            head_text_buffer: WeakEntity::new_invalid(),
            index_text_buffer: WeakEntity::new_invalid(),
            index_text_buffer_language_enabled: Default::default(),
            head_changed: Default::default(),
            index_changed: Default::default(),
            language_changed: Default::default(),
            file: Default::default(),
            last_whitespace_diff_mode,
            last_word_diff_enabled,
            conflict_updated_futures: Default::default(),
            conflict_set: Default::default(),
            reparse_conflict_markers_task: Default::default(),
        }
    }

    fn set_file(&mut self, file: Option<Arc<dyn language::File>>, cx: &mut App) {
        self.file = file.clone();
        if let Some(diff) = self.unstaged_diff() {
            diff.update(cx, |diff, _| diff.set_file(file.clone()));
        }
        if let Some(diff) = self.staged_diff() {
            diff.update(cx, |diff, _| diff.set_file(file.clone()));
        }
        if let Some(diff) = self.uncommitted_diff() {
            diff.update(cx, |diff, _| diff.set_file(file.clone()));
        }
        for weak_diff in self.oid_diffs.values() {
            if let Some(diff) = weak_diff.upgrade() {
                diff.update(cx, |diff, _| diff.set_file(file.clone()));
            }
        }
    }

    fn get_or_create_head_text_buffer(&mut self, cx: &mut Context<Self>) -> Entity<Buffer> {
        if let Some(buffer) = self.head_text_buffer.upgrade() {
            return buffer;
        }
        let head_text = self.head_text.clone();
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(head_text.as_deref().unwrap_or(""), cx);
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        self.head_text_buffer = buffer.downgrade();
        buffer
    }

    fn index_text_buffer(&self) -> Option<Entity<Buffer>> {
        self.index_text_buffer.upgrade()
    }

    fn get_or_create_index_text_buffer(
        &mut self,
        file: Option<Arc<dyn language::File>>,
        cx: &mut Context<Self>,
    ) -> Entity<Buffer> {
        if let Some(buffer) = self.index_text_buffer.upgrade() {
            if let Some(file) = file {
                buffer.update(cx, |buffer, cx| buffer.file_updated(file, cx));
            }
            return buffer;
        }
        let index_text = self.index_text.clone();
        let buffer = cx.new(|cx| {
            let mut buffer = Buffer::local(index_text.as_deref().unwrap_or(""), cx);
            if let Some(file) = file {
                buffer.file_updated(file, cx);
            }
            buffer.set_capability(Capability::ReadOnly, cx);
            buffer
        });
        self.index_text_buffer = buffer.downgrade();
        buffer
    }

    #[ztracing::instrument(skip_all)]
    fn buffer_language_changed(&mut self, buffer: Entity<Buffer>, cx: &mut Context<Self>) {
        self.language = buffer.read(cx).language().cloned();
        self.language_changed = true;
        self.recalculate_diffs(buffer.read(cx).text_snapshot(), cx);
    }

    fn reparse_conflict_markers(
        &mut self,
        buffer: text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();

        let Some(conflict_set) = self
            .conflict_set
            .as_ref()
            .and_then(|conflict_set| conflict_set.upgrade())
        else {
            return rx;
        };

        let has_conflict = conflict_set.read_with(cx, |conflict_set, _| conflict_set.has_conflict);
        if !has_conflict {
            self.reparse_conflict_markers_task = None;
            self.conflict_updated_futures.clear();
            return rx;
        }

        let old_snapshot = conflict_set.read_with(cx, |conflict_set, _| conflict_set.snapshot());
        self.conflict_updated_futures.push(tx);
        self.reparse_conflict_markers_task = Some(cx.spawn(async move |this, cx| {
            let (snapshot, changed_range) = cx
                .background_spawn(async move {
                    let new_snapshot = ConflictSet::parse(&buffer);
                    let changed_range = old_snapshot.compare(&new_snapshot, &buffer);
                    (new_snapshot, changed_range)
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(conflict_set) = &this.conflict_set {
                    conflict_set
                        .update(cx, |conflict_set, cx| {
                            if conflict_set.has_conflict {
                                conflict_set.set_snapshot(snapshot, changed_range, cx);
                            }
                        })
                        .ok();
                }
                let futures = std::mem::take(&mut this.conflict_updated_futures);
                for tx in futures {
                    tx.send(()).ok();
                }
            })
        }));

        rx
    }

    fn unstaged_diff(&self) -> Option<Entity<BufferDiff>> {
        self.unstaged_diff.as_ref().and_then(|set| set.upgrade())
    }

    fn staged_diff(&self) -> Option<Entity<BufferDiff>> {
        self.staged_diff.as_ref().and_then(|(set, _)| set.upgrade())
    }

    fn staged_diff_and_index_text_buffer(&self) -> Option<(Entity<BufferDiff>, Entity<Buffer>)> {
        let (diff, index_text_buffer) = self.staged_diff.as_ref()?;
        Some((diff.upgrade()?, index_text_buffer.clone()))
    }

    fn uncommitted_diff(&self) -> Option<Entity<BufferDiff>> {
        self.uncommitted_diff.as_ref().and_then(|set| set.upgrade())
    }

    fn oid_diff(&self, oid: Option<git::Oid>) -> Option<Entity<BufferDiff>> {
        self.oid_diffs.get(&oid).and_then(|weak| weak.upgrade())
    }

    /// Whether the index text is known to match the committed text, without
    /// comparing their contents. Always true when both texts were set by a
    /// single `DiffBasesChange::SetBoth`, which shares one allocation between
    /// them. May be false even when the contents are equal, if the texts were
    /// loaded separately.
    fn index_matches_head(&self) -> bool {
        match (self.index_text.as_ref(), self.head_text.as_ref()) {
            (Some(index), Some(head)) => Arc::ptr_eq(index, head),
            (None, None) => true,
            _ => false,
        }
    }

    /// Removes the pending index edits touching any of `ranges`, returning
    /// their ranges.
    fn remove_overlapping_pending_index_edits(
        &mut self,
        ranges: &[Range<usize>],
    ) -> Vec<Range<usize>> {
        let mut removed = Vec::new();
        if let Some(edits) = &mut self.pending_index_edits {
            edits.retain(|(existing, _)| {
                let touched = ranges
                    .iter()
                    .any(|footprint| index_ranges_touch(existing, footprint));
                if touched {
                    removed.push(existing.clone());
                }
                !touched
            });
        }
        removed
    }

    fn insert_pending_index_edits(&mut self, edits: PendingIndexEdits) {
        match edits {
            None => {
                self.pending_index_edits = None;
            }
            Some(new_edits) => {
                let mut edits = self.pending_index_edits.take().unwrap_or_default();
                for (range, replacement) in new_edits {
                    edits.retain(|(existing, _)| !index_ranges_touch(existing, &range));
                    let position =
                        edits.partition_point(|(existing, _)| existing.start < range.start);
                    edits.insert(position, (range, replacement));
                }
                self.pending_index_edits = Some(edits);
            }
        }
    }

    fn pending_index_text(&self, cx: &App) -> Option<Rope> {
        let index_text_buffer = self.index_text_buffer.upgrade()?;
        let edits = self.pending_index_edits.as_ref()?;
        #[cfg(debug_assertions)]
        for window in edits.windows(2) {
            debug_assert!(window[0].0.end <= window[1].0.start);
        }
        let mut index_text = index_text_buffer.read(cx).text_snapshot().as_rope().clone();
        for (old_range, replacement_text) in edits.iter().rev() {
            index_text.replace(old_range.clone(), replacement_text);
        }
        Some(index_text)
    }

    fn clear_pending_index_edits(&mut self) {
        self.pending_index_edits = Some(Vec::new());
    }

    fn clear_pending_hunks(&mut self, cx: &mut Context<Self>) {
        for diff in [
            self.uncommitted_diff(),
            self.unstaged_diff(),
            self.staged_diff(),
        ]
        .into_iter()
        .flatten()
        {
            diff.update(cx, |diff, cx| diff.clear_pending_hunks(cx));
        }
    }

    fn mark_whole_file_stage_or_unstage_pending(
        &mut self,
        stage: bool,
        buffer_snapshot: &text::BufferSnapshot,
        cx: &mut Context<Self>,
    ) {
        if let Some(uncommitted_diff) = self.uncommitted_diff() {
            uncommitted_diff.update(cx, |uncommitted_diff, cx| {
                uncommitted_diff.mark_all_hunks_pending(stage, buffer_snapshot, cx);
            });
        }

        if stage {
            if let Some(unstaged_diff) = self.unstaged_diff() {
                unstaged_diff.update(cx, |unstaged_diff, cx| {
                    unstaged_diff.suppress_all_hunks_pending(buffer_snapshot, cx);
                });
            }
        } else if let Some(staged_diff) = self.staged_diff()
            && let Some(index_text_buffer) = self.index_text_buffer()
        {
            let index_snapshot = index_text_buffer.read(cx).text_snapshot();
            staged_diff.update(cx, |staged_diff, cx| {
                staged_diff.suppress_all_hunks_pending(&index_snapshot, cx);
            });
        }
    }

    fn clear_pending_index_edits_and_hunks(&mut self, cx: &mut Context<Self>) {
        self.clear_pending_index_edits();
        self.clear_pending_hunks(cx);
    }

    fn handle_base_texts_updated(
        &mut self,
        buffer: text::BufferSnapshot,
        message: proto::UpdateDiffBases,
        cx: &mut Context<Self>,
    ) {
        use proto::update_diff_bases::Mode;

        let Some(mode) = Mode::try_from(message.mode).ok() else {
            return;
        };

        let diff_bases_change = match mode {
            Mode::HeadOnly => Some(DiffBasesChange::SetHead(message.committed_text)),
            Mode::IndexOnly => Some(DiffBasesChange::SetIndex(message.staged_text)),
            Mode::IndexMatchesHead => Some(DiffBasesChange::SetBoth(message.committed_text)),
            Mode::IndexAndHead => Some(DiffBasesChange::SetEach {
                index: message.staged_text,
                head: message.committed_text,
            }),
            Mode::Unchanged => None,
        };

        self.diff_bases_changed(buffer, diff_bases_change, cx);
    }

    pub fn wait_for_recalculation(&mut self) -> Option<impl Future<Output = ()> + use<>> {
        if *self.recalculating_tx.borrow() {
            let mut rx = self.recalculating_tx.subscribe();
            Some(async move {
                loop {
                    let is_recalculating = rx.recv().await;
                    if is_recalculating != Some(true) {
                        break;
                    }
                }
            })
        } else {
            None
        }
    }

    fn diff_bases_changed(
        &mut self,
        buffer: text::BufferSnapshot,
        diff_bases_change: Option<DiffBasesChange>,
        cx: &mut Context<Self>,
    ) {
        match diff_bases_change {
            Some(DiffBasesChange::SetIndex(index)) => {
                self.index_text = index.map(|mut index| {
                    text::LineEnding::normalize(&mut index);
                    Arc::from(index.as_str())
                });
                self.index_changed = true;
            }
            Some(DiffBasesChange::SetHead(head)) => {
                self.head_text = head.map(|mut head| {
                    text::LineEnding::normalize(&mut head);
                    Arc::from(head.as_str())
                });
                self.head_changed = true;
            }
            Some(DiffBasesChange::SetBoth(text)) => {
                let text = text.map(|mut text| {
                    text::LineEnding::normalize(&mut text);
                    Arc::from(text.as_str())
                });
                self.head_text = text.clone();
                self.index_text = text;
                self.head_changed = true;
                self.index_changed = true;
            }
            Some(DiffBasesChange::SetEach { index, head }) => {
                self.index_text = index.map(|mut index| {
                    text::LineEnding::normalize(&mut index);
                    Arc::from(index.as_str())
                });
                self.index_changed = true;
                self.head_text = head.map(|mut head| {
                    text::LineEnding::normalize(&mut head);
                    Arc::from(head.as_str())
                });
                self.head_changed = true;
            }
            None => {}
        }

        self.recalculate_diffs(buffer, cx)
    }

    #[ztracing::instrument(skip_all)]
    fn recalculate_diffs(&mut self, buffer: text::BufferSnapshot, cx: &mut Context<Self>) {
        *self.recalculating_tx.borrow_mut() = true;

        let language = self.language.clone();
        if cx.has_global::<SettingsStore>() {
            let language_name = language.as_ref().map(|language| language.name());
            let settings =
                LanguageSettings::resolve_for_file(self.file.as_ref(), language_name.as_ref(), cx);
            self.last_whitespace_diff_mode = settings.whitespace_diff_mode;
            self.last_word_diff_enabled = settings.word_diff_enabled;
        }
        let language_registry = self.language_registry.clone();
        let unstaged_diff = self.unstaged_diff();
        let staged_diff = self.staged_diff();
        let uncommitted_diff = self.uncommitted_diff();
        let head = self.head_text.clone();
        let index = self.index_text.clone();
        let head_text_buffer = self.head_text_buffer.upgrade();
        let index_text_buffer = self.index_text_buffer.upgrade();
        let index_text_buffer_language_enabled = self.index_text_buffer_language_enabled;
        let index_changed = self.index_changed;
        let head_changed = self.head_changed;
        let language_changed = self.language_changed;
        let prev_hunk_staging_operation_count = self.hunk_staging_operation_count_as_of_write;
        let index_matches_head = self.index_matches_head();

        let oid_diffs: Vec<(
            Option<git::Oid>,
            Entity<BufferDiff>,
            Entity<Buffer>,
            Option<Arc<str>>,
        )> = self
            .oid_diffs
            .iter()
            .filter_map(|(oid, weak)| {
                let diff = weak.upgrade()?;
                let base_text_buffer = diff.read(cx).base_text_buffer().clone();
                let base_text = match oid {
                    Some(oid) => Some(self.oid_texts.get(oid)?.clone()),
                    None => None,
                };
                Some((*oid, diff, base_text_buffer, base_text))
            })
            .collect();

        self.oid_diffs.retain(|oid, weak| {
            let alive = weak.upgrade().is_some();
            if !alive {
                if let Some(oid) = oid {
                    self.oid_texts.remove(oid);
                }
            }
            alive
        });
        if self
            .staged_diff
            .as_ref()
            .is_some_and(|(weak, _)| !weak.is_upgradable())
        {
            self.staged_diff = None;
        }
        self.recalculate_diff_task = Some(cx.spawn(async move |this, cx| {
            log::debug!(
                "start recalculating diffs for buffer {}",
                buffer.remote_id()
            );

            if index_text_buffer_language_enabled
                && let Some(index_text_buffer) = &index_text_buffer
            {
                index_text_buffer.update(cx, |index_text_buffer, cx| {
                    if let Some(language_registry) = language_registry.clone() {
                        index_text_buffer.set_language_registry(language_registry);
                    }
                    index_text_buffer.set_language_async(language.clone(), cx);
                });
            }
            if let Some(head_text_buffer) = &head_text_buffer {
                head_text_buffer.update(cx, |head_text_buffer, cx| {
                    if let Some(language_registry) = language_registry.clone() {
                        head_text_buffer.set_language_registry(language_registry);
                    }
                    head_text_buffer.set_language_async(language.clone(), cx);
                });
            }

            for (_, _, base_text_buffer, _) in &oid_diffs {
                base_text_buffer.update(cx, |base_text_buffer, cx| {
                    if let Some(language_registry) = language_registry.clone() {
                        base_text_buffer.set_language_registry(language_registry);
                    }
                    base_text_buffer.set_language_async(language.clone(), cx);
                });
            }

            let mut edited_index_text = None;

            let index_text_snapshot = if let Some(index_text_buffer) = &index_text_buffer
                && (unstaged_diff.is_some() || staged_diff.is_some())
            {
                let index_text_snapshot = if index_changed || language_changed {
                    let new_index_text = index.clone().unwrap_or_default();
                    let index_text_diff = index_text_buffer
                        .update(cx, |index_text_buffer, cx| {
                            index_text_buffer.diff(new_index_text.clone(), cx)
                        })
                        .await;
                    let edited = index_text_buffer
                        .update(cx, |index_text_buffer, cx| {
                            index_text_buffer.snapshot_with_edits(index_text_diff.edits, cx)
                        })
                        .await;
                    let snapshot = edited.snapshot().clone();
                    edited_index_text = Some(edited);
                    snapshot
                } else {
                    index_text_buffer.read_with(cx, |buffer, _| buffer.snapshot())
                };
                Some(index_text_snapshot)
            } else {
                None
            };

            let mut new_unstaged_diff = None;

            if let (Some(unstaged_diff), Some(index_text_snapshot)) =
                (unstaged_diff.as_ref(), index_text_snapshot.as_ref())
            {
                new_unstaged_diff = Some(
                    cx.update(|cx| {
                        unstaged_diff.update(cx, |unstaged_diff, _| {
                            unstaged_diff.set_settings_language(language.clone());
                        });
                        unstaged_diff.read(cx).update_diff(
                            buffer.clone(),
                            index_text_snapshot,
                            index.clone(),
                            cx,
                        )
                    })
                    .await,
                );
            }

            // Dropping BufferDiff can be expensive, so yield back to the event loop
            // for a bit
            yield_now().await;

            let mut edited_head_text = None;
            let mut new_staged_diff = None;
            let mut new_uncommitted_diff = None;
            if let Some(head_text_buffer) = &head_text_buffer
                && (staged_diff.is_some() || uncommitted_diff.is_some())
            {
                let head_base_text_exists = head.is_some();
                let head_text_snapshot = if head_changed || language_changed {
                    let new_head_text = head.clone().unwrap_or_default();
                    let head_text_diff = head_text_buffer
                        .update(cx, |head_text_buffer, cx| {
                            head_text_buffer.diff(new_head_text.clone(), cx)
                        })
                        .await;
                    let edited = head_text_buffer
                        .update(cx, |base_text_buffer, cx| {
                            base_text_buffer.snapshot_with_edits(head_text_diff.edits, cx)
                        })
                        .await;
                    let snapshot = edited.snapshot().clone();
                    edited_head_text = Some(edited);
                    snapshot
                } else {
                    head_text_buffer.read_with(cx, |buffer, _| buffer.snapshot())
                };
                if let (Some(staged_diff), Some(index_base_text_snapshot)) =
                    (staged_diff.as_ref(), index_text_snapshot.as_ref())
                {
                    new_staged_diff = Some(
                        cx.update(|cx| {
                            staged_diff.read(cx).update_diff(
                                index_base_text_snapshot.text.clone(),
                                &head_text_snapshot,
                                head.clone(),
                                cx,
                            )
                        })
                        .await,
                    );
                }

                if let Some(uncommitted_diff) = &uncommitted_diff {
                    new_uncommitted_diff = if index_matches_head {
                        new_unstaged_diff.clone().map(|mut update| {
                            update.set_base_text_snapshot(
                                head_text_snapshot.clone(),
                                head_base_text_exists,
                            );
                            update
                        })
                    } else {
                        None
                    };
                    if new_uncommitted_diff.is_none() {
                        new_uncommitted_diff = Some(
                            cx.update(|cx| {
                                uncommitted_diff.read(cx).update_diff(
                                    buffer.clone(),
                                    &head_text_snapshot,
                                    head.clone(),
                                    cx,
                                )
                            })
                            .await,
                        );
                    }
                }
            }

            // Dropping BufferDiff can be expensive, so yield back to the event loop
            // for a bit
            yield_now().await;

            for (oid, oid_diff, base_text_buffer, base_text) in oid_diffs {
                let base_text_snapshot =
                    base_text_buffer.read_with(cx, |buffer, _| buffer.snapshot());
                let new_oid_diff = cx
                    .update(|cx| {
                        oid_diff.read(cx).update_diff(
                            buffer.clone(),
                            &base_text_snapshot,
                            base_text.clone(),
                            cx,
                        )
                    })
                    .await;

                oid_diff.update(cx, |diff, cx| diff.set_snapshot(new_oid_diff, cx));

                log::debug!(
                    "finished recalculating oid diff for buffer {} oid {:?}",
                    buffer.remote_id(),
                    oid
                );

                yield_now().await;
            }

            let cancel = this.update(cx, |this, _| {
                // This checks whether all pending stage/unstage operations
                // have quiesced (i.e. both the corresponding write and the
                // read of that write have completed). If not, then we cancel
                // this recalculation attempt to avoid invalidating pending
                // state too quickly; another recalculation will come along
                // later and clear the pending state once the state of the index has settled.
                if this.hunk_staging_operation_count > prev_hunk_staging_operation_count {
                    *this.recalculating_tx.borrow_mut() = false;
                    true
                } else {
                    false
                }
            })?;
            if cancel {
                log::debug!(
                    concat!(
                        "aborting recalculating diffs for buffer {}",
                        "due to subsequent hunk operations",
                    ),
                    buffer.remote_id()
                );
                return Ok(());
            }

            this.update(cx, |this, cx| {
                this.clear_pending_index_edits();

                if let (Some(staged_diff), Some(new_staged_diff)) =
                    (staged_diff.as_ref(), new_staged_diff.clone())
                {
                    staged_diff.update(cx, |diff, cx| {
                        if let Some(edited_base_text) = edited_index_text.take()
                            && let Some(index_text_buffer) = &index_text_buffer
                        {
                            index_text_buffer.update(cx, |index_text_buffer, cx| {
                                index_text_buffer.fast_forward(edited_base_text, cx)
                            });
                        }
                        if let Some(edited_head_text) = edited_head_text.take()
                            && let Some(head_text_buffer) = &head_text_buffer
                        {
                            head_text_buffer.update(cx, |head_text_buffer, cx| {
                                head_text_buffer.fast_forward(edited_head_text, cx)
                            });
                        }
                        diff.set_snapshot_with_secondary(new_staged_diff, None, true, cx)
                    });
                }

                let unstaged_changed_range = if let (Some(unstaged_diff), Some(new_unstaged_diff)) =
                    (unstaged_diff.as_ref(), new_unstaged_diff.clone())
                {
                    Some(unstaged_diff.update(cx, |diff, cx| {
                        if let Some(edited_index_text) = edited_index_text.take()
                            && let Some(index_text_buffer) = &index_text_buffer
                        {
                            index_text_buffer.update(cx, |index_text_buffer, cx| {
                                index_text_buffer.fast_forward(edited_index_text, cx)
                            });
                        }
                        diff.set_snapshot_with_secondary(new_unstaged_diff, None, true, cx)
                    }))
                } else {
                    None
                };

                if let (Some(uncommitted_diff), Some(new_uncommitted_diff)) =
                    (uncommitted_diff.as_ref(), new_uncommitted_diff.clone())
                {
                    uncommitted_diff.update(cx, |diff, cx| {
                        if let Some(edited_base_text) = edited_head_text.take()
                            && let Some(head_text_buffer) = &head_text_buffer
                        {
                            head_text_buffer.update(cx, |head_text_buffer, cx| {
                                head_text_buffer.fast_forward(edited_base_text, cx)
                            });
                        }
                        diff.set_snapshot_with_secondary(
                            new_uncommitted_diff,
                            unstaged_changed_range.flatten(),
                            true,
                            cx,
                        )
                    });
                }
            })?;

            yield_now().await;

            log::debug!(
                "finished recalculating diffs for buffer {}",
                buffer.remote_id()
            );

            if let Some(this) = this.upgrade() {
                this.update(cx, |this, _| {
                    this.index_changed = false;
                    this.head_changed = false;
                    this.language_changed = false;
                    *this.recalculating_tx.borrow_mut() = false;
                });
            }

            Ok(())
        }));
    }
}

fn make_remote_delegate(
    this: Entity<GitStore>,
    project_id: u64,
    repository_id: RepositoryId,
    askpass_id: u64,
    cx: &mut AsyncApp,
) -> AskPassDelegate {
    AskPassDelegate::new(cx, move |prompt, tx, cx| {
        this.update(cx, |this, cx| {
            let Some((client, _)) = this.downstream_client() else {
                return;
            };
            let response = client.request(proto::AskPassRequest {
                project_id,
                repository_id: repository_id.to_proto(),
                askpass_id,
                prompt,
            });
            cx.spawn(async move |_, _| {
                let mut response = response.await?.response;
                tx.send(EncryptedPassword::try_from(response.as_ref())?)
                    .ok();
                response.zeroize();
                anyhow::Ok(())
            })
            .detach_and_log_err(cx);
        });
    })
}

async fn request_remote_password(
    delegates: &RemoteAskPassDelegates,
    askpass_id: u64,
    prompt: String,
) -> Result<EncryptedPassword> {
    let (password_request, operation_cancellation) = {
        let mut delegates = delegates.lock();
        let delegate = delegates
            .get_mut(&askpass_id)
            .context("remote Git operation no longer exists")?;
        if delegate.active_request_cancellation.is_some() {
            bail!("another askpass request is already active");
        }

        let (cancellation_sender, cancellation_receiver) = oneshot::channel();
        let password_request = delegate.delegate.ask_password(prompt);
        delegate.active_request_cancellation = Some(cancellation_sender);
        (password_request.fuse(), cancellation_receiver.fuse())
    };

    futures::pin_mut!(password_request, operation_cancellation);
    let response = futures::select_biased! {
        response = password_request => response,
        _ = operation_cancellation => None,
    };

    let mut delegates = delegates.lock();
    let delegate = delegates
        .get_mut(&askpass_id)
        .context("remote Git operation ended while awaiting askpass")?;
    delegate.active_request_cancellation.take();

    response.context("askpass cancelled")
}

impl RepositoryId {
    pub fn to_proto(self) -> u64 {
        self.0
    }

    pub fn from_proto(id: u64) -> Self {
        RepositoryId(id)
    }
}

impl RepositorySnapshot {
    fn empty(
        id: RepositoryId,
        work_directory_abs_path: Arc<Path>,
        repository_dir_abs_path: Option<Arc<Path>>,
        dot_git_abs_path: Option<Arc<Path>>,
        common_dir_abs_path: Option<Arc<Path>>,
        path_style: PathStyle,
    ) -> Self {
        let repository_dir_abs_path =
            repository_dir_abs_path.unwrap_or_else(|| work_directory_abs_path.join(".git").into());
        let dot_git_abs_path =
            dot_git_abs_path.unwrap_or_else(|| work_directory_abs_path.join(".git").into());
        let common_dir_abs_path =
            common_dir_abs_path.unwrap_or_else(|| repository_dir_abs_path.clone());

        Self {
            id,
            statuses_by_path: Default::default(),
            repository_dir_abs_path,
            dot_git_abs_path,
            common_dir_abs_path,
            work_directory_abs_path,
            branch: None,
            branch_list: Arc::from([]),
            branch_list_error: None,
            remote_default_branch: None,
            head_commit: None,
            scan_id: 0,
            merge: Default::default(),
            remote_origin_url: None,
            remote_upstream_url: None,
            stash_entries: Default::default(),
            linked_worktrees: Arc::from([]),
            path_style,
        }
    }

    fn initial_update(&self, project_id: u64) -> proto::UpdateRepository {
        proto::UpdateRepository {
            branch_summary: self.branch.as_ref().map(branch_to_proto),
            branch_list: self.branch_list.iter().map(branch_to_proto).collect(),
            branch_list_error: self
                .branch_list_error
                .as_ref()
                .map(|error| error.to_string()),
            head_commit_details: self.head_commit.as_ref().map(commit_details_to_proto),
            updated_statuses: self
                .statuses_by_path
                .iter()
                .map(|entry| entry.to_proto())
                .collect(),
            removed_statuses: Default::default(),
            current_merge_conflicts: self
                .merge
                .merge_heads_by_conflicted_path
                .iter()
                .map(|(repo_path, _)| repo_path.as_unix_str().to_owned())
                .collect(),
            merge_message: self.merge.message.as_ref().map(|msg| msg.to_string()),
            project_id,
            id: self.id.to_proto(),
            abs_path: self.work_directory_abs_path.to_string_lossy().into_owned(),
            entry_ids: vec![self.id.to_proto()],
            scan_id: self.scan_id,
            is_last_update: true,
            stash_entries: self
                .stash_entries
                .entries
                .iter()
                .map(stash_to_proto)
                .collect(),
            remote_upstream_url: self.remote_upstream_url.clone(),
            remote_origin_url: self.remote_origin_url.clone(),
            remote_default_branch: self.remote_default_branch.as_ref().map(ToString::to_string),
            repository_dir_abs_path: Some(
                self.repository_dir_abs_path.to_string_lossy().into_owned(),
            ),
            common_dir_abs_path: Some(self.common_dir_abs_path.to_string_lossy().into_owned()),
            linked_worktrees: self
                .linked_worktrees
                .iter()
                .map(worktree_to_proto)
                .collect(),
        }
    }

    fn build_update(&self, old: &Self, project_id: u64) -> proto::UpdateRepository {
        let mut updated_statuses: Vec<proto::StatusEntry> = Vec::new();
        let mut removed_statuses: Vec<String> = Vec::new();

        let mut new_statuses = self.statuses_by_path.iter();
        let mut old_statuses = old.statuses_by_path.iter();

        let mut current_new_entry = new_statuses.next();
        let mut current_old_entry = old_statuses.next();
        loop {
            match (current_new_entry, current_old_entry) {
                (Some(new_entry), Some(old_entry)) => {
                    match new_entry.repo_path.cmp(&old_entry.repo_path) {
                        Ordering::Less => {
                            updated_statuses.push(new_entry.to_proto());
                            current_new_entry = new_statuses.next();
                        }
                        Ordering::Equal => {
                            if new_entry.status != old_entry.status
                                || new_entry.diff_stat != old_entry.diff_stat
                            {
                                updated_statuses.push(new_entry.to_proto());
                            }
                            current_old_entry = old_statuses.next();
                            current_new_entry = new_statuses.next();
                        }
                        Ordering::Greater => {
                            removed_statuses.push(old_entry.repo_path.as_unix_str().to_owned());
                            current_old_entry = old_statuses.next();
                        }
                    }
                }
                (None, Some(old_entry)) => {
                    removed_statuses.push(old_entry.repo_path.as_unix_str().to_owned());
                    current_old_entry = old_statuses.next();
                }
                (Some(new_entry), None) => {
                    updated_statuses.push(new_entry.to_proto());
                    current_new_entry = new_statuses.next();
                }
                (None, None) => break,
            }
        }

        proto::UpdateRepository {
            branch_summary: self.branch.as_ref().map(branch_to_proto),
            branch_list: self.branch_list.iter().map(branch_to_proto).collect(),
            branch_list_error: self
                .branch_list_error
                .as_ref()
                .map(|error| error.to_string()),
            head_commit_details: self.head_commit.as_ref().map(commit_details_to_proto),
            updated_statuses,
            removed_statuses,
            current_merge_conflicts: self
                .merge
                .merge_heads_by_conflicted_path
                .iter()
                .map(|(path, _)| path.as_unix_str().to_owned())
                .collect(),
            merge_message: self.merge.message.as_ref().map(|msg| msg.to_string()),
            project_id,
            id: self.id.to_proto(),
            abs_path: self.work_directory_abs_path.to_string_lossy().into_owned(),
            entry_ids: vec![],
            scan_id: self.scan_id,
            is_last_update: true,
            stash_entries: self
                .stash_entries
                .entries
                .iter()
                .map(stash_to_proto)
                .collect(),
            remote_upstream_url: self.remote_upstream_url.clone(),
            remote_origin_url: self.remote_origin_url.clone(),
            remote_default_branch: self.remote_default_branch.as_ref().map(ToString::to_string),
            repository_dir_abs_path: Some(
                self.repository_dir_abs_path.to_string_lossy().into_owned(),
            ),
            common_dir_abs_path: Some(self.common_dir_abs_path.to_string_lossy().into_owned()),
            linked_worktrees: self
                .linked_worktrees
                .iter()
                .map(worktree_to_proto)
                .collect(),
        }
    }

    /// Returns the main worktree path for this repository, if one exists.
    ///
    /// Linked worktrees attached to bare repositories do not have a main
    /// worktree. For linked worktrees attached to a non-bare repository, the
    /// common Git directory is the main worktree's `.git` directory.
    pub fn main_worktree_abs_path(&self) -> Option<&Path> {
        if self.is_linked_worktree() {
            if self.path_style.file_name(self.common_dir_abs_path.as_ref())
                == Some(std::ffi::OsStr::new(".git"))
            {
                self.path_style.parent(self.common_dir_abs_path.as_ref())
            } else {
                None
            }
        } else {
            Some(self.work_directory_abs_path.as_ref())
        }
    }

    /// The path that anchors a linked worktree's location: the main worktree
    /// when one exists, otherwise the repository's identity path (relevant for
    /// bare repositories).
    pub fn linked_worktree_anchor_path(&self) -> &Path {
        self.main_worktree_abs_path()
            .unwrap_or_else(|| repo_identity_path(&self.common_dir_abs_path, self.path_style))
    }

    /// Computes the path where a new linked worktree for this repository
    /// would be created, based on the `git.worktree_directory` setting.
    pub fn path_for_new_linked_worktree(
        &self,
        worktree_name: &str,
        worktree_directory_setting: &str,
    ) -> Result<PathBuf> {
        anyhow::ensure!(
            !self.path_style.has_root(Path::new(worktree_name)),
            "worktree name must not contain a root directory component"
        );

        let repository_anchor = self.linked_worktree_anchor_path();
        let project_name = self
            .path_style
            .file_name(repository_anchor)
            .ok_or_else(|| anyhow!("git repo must have a directory name"))?;
        let directory = worktrees_directory_for_repo(
            repository_anchor,
            worktree_directory_setting,
            self.path_style,
        )?;
        let worktree_directory = self
            .path_style
            .normalize_lexically(self.path_style.join(&directory, worktree_name));

        anyhow::ensure!(
            self.path_style.starts_with(&worktree_directory, &directory),
            "Worktree name {worktree_name:?} resolves to {worktree_directory:?}, \
             which is outside the configured worktree directory {directory:?}"
        );

        Ok(self.path_style.join(&worktree_directory, project_name))
    }

    /// Returns true if this repository is a linked worktree, that is, one that
    /// was created from another worktree.
    ///
    /// Returns `false` for both the main worktree and submodules.
    pub fn is_linked_worktree(&self) -> bool {
        self.repository_dir_abs_path != self.common_dir_abs_path
    }

    pub fn linked_worktrees(&self) -> &[GitWorktree] {
        &self.linked_worktrees
    }

    pub fn status(&self) -> impl Iterator<Item = StatusEntry> + '_ {
        self.statuses_by_path.iter().cloned()
    }

    pub fn status_summary(&self) -> GitSummary {
        self.statuses_by_path.summary().item_summary
    }

    pub fn status_for_path(&self, path: &RepoPath) -> Option<StatusEntry> {
        self.statuses_by_path
            .get(&PathKey(path.as_ref().clone()), ())
            .cloned()
    }

    pub fn abs_path_to_repo_path(&self, abs_path: &Path) -> Option<RepoPath> {
        Self::abs_path_to_repo_path_inner(&self.work_directory_abs_path, abs_path, self.path_style)
    }

    pub fn repo_path_to_abs_path(&self, repo_path: &RepoPath) -> PathBuf {
        let repo_path = repo_path.display(self.path_style);
        self.path_style
            .join(&self.work_directory_abs_path, repo_path.as_ref())
    }

    #[inline]
    fn abs_path_to_repo_path_inner(
        work_directory_abs_path: &Path,
        abs_path: &Path,
        path_style: PathStyle,
    ) -> Option<RepoPath> {
        let rel_path = path_style
            .strip_prefix(abs_path, work_directory_abs_path)
            .ok()
            .and_then(|path| RelPath::new(path, path_style).ok())?;
        Some(RepoPath::from_rel_path(&rel_path))
    }

    pub fn had_conflict_on_last_merge_head_change(&self, repo_path: &RepoPath) -> bool {
        self.merge
            .merge_heads_by_conflicted_path
            .contains_key(repo_path)
    }

    pub fn has_conflict(&self, repo_path: &RepoPath) -> bool {
        let had_conflict_on_last_merge_head_change = self
            .merge
            .merge_heads_by_conflicted_path
            .contains_key(repo_path);
        let has_conflict_currently = self
            .status_for_path(repo_path)
            .is_some_and(|entry| entry.status.is_conflicted());
        had_conflict_on_last_merge_head_change || has_conflict_currently
    }

    /// This is the name that will be displayed in the repository selector for this repository.
    pub fn display_name(&self) -> SharedString {
        self.work_directory_abs_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
            .into()
    }
}

/// Computes the label to show for each of the given repositories: the leaf
/// directory name on its own where that already identifies the repository, and
/// as many parent components as it takes to tell colliding names apart where it
/// does not.
///
/// A workspace that checks every project out into a directory of the same name
/// would otherwise render as a list of identical rows — git submodules parked
/// under `<service>/src`, or worktrees under `<project>/<worktree>`.
pub fn disambiguated_display_names(
    work_directory_abs_paths: &[Arc<Path>],
    path_style: PathStyle,
) -> Vec<SharedString> {
    // Leaf first, so a depth counts back from the directory name. `Path` would split
    // by the host's rules, but a remote project's paths follow the remote's style,
    // so split on the project's own separators instead.
    let components: Vec<Vec<String>> = work_directory_abs_paths
        .iter()
        .map(|path| {
            let path = path.to_string_lossy();
            let mut components: Vec<String> = path
                .split(path_style.separators_ch())
                // `.` and `..` are not names a label can be built from, and the
                // `Path::components` this replaces dropped them too.
                .filter(|component| !matches!(*component, "" | "." | ".."))
                .map(str::to_owned)
                .collect();
            // A label is a suffix of the path, never the whole of it, which the root
            // is already excluded from; drop a Windows drive prefix for the same
            // reason, so a label is never capped at `C:`.
            if path_style == PathStyle::Windows
                && components
                    .first()
                    .is_some_and(|component| component.ends_with(':'))
            {
                components.remove(0);
            }
            components.reverse();
            if components.is_empty() {
                vec![path.into_owned()]
            } else {
                components
            }
        })
        .collect();
    let label = |components: &Vec<String>, detail: usize| -> String {
        components
            .iter()
            .take(detail + 1)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(path_style.primary_separator())
    };
    let details = util::disambiguate::compute_disambiguation_details(&components, label);
    components
        .iter()
        .zip(details)
        .map(|(components, detail)| label(components, detail).into())
        .collect()
}

pub fn stash_to_proto(entry: &StashEntry) -> proto::StashEntry {
    proto::StashEntry {
        oid: entry.oid.as_bytes().to_vec(),
        message: entry.message.clone(),
        branch: entry.branch.clone(),
        index: entry.index as u64,
        timestamp: entry.timestamp,
    }
}

pub fn proto_to_stash(entry: &proto::StashEntry) -> Result<StashEntry> {
    Ok(StashEntry {
        oid: Oid::from_bytes(&entry.oid)?,
        message: entry.message.clone(),
        index: entry.index as usize,
        branch: entry.branch.clone(),
        timestamp: entry.timestamp,
    })
}

impl MergeDetails {
    async fn update(
        &mut self,
        backend: &Arc<dyn GitRepository>,
        current_conflicted_paths: Vec<RepoPath>,
    ) -> bool {
        log::debug!("load merge details");
        self.message = backend.merge_message().await.map(SharedString::from);
        let heads = backend
            .revparse_batch(vec![
                "MERGE_HEAD".into(),
                "CHERRY_PICK_HEAD".into(),
                "REBASE_HEAD".into(),
                "REVERT_HEAD".into(),
                "APPLY_HEAD".into(),
            ])
            .await
            .log_err()
            .unwrap_or_default()
            .into_iter()
            .map(|opt| opt.map(SharedString::from))
            .collect::<Vec<_>>();

        let mut conflicts_changed = false;

        // Record the merge state for newly conflicted paths
        for path in &current_conflicted_paths {
            if self.merge_heads_by_conflicted_path.get(&path).is_none() {
                conflicts_changed = true;
                self.merge_heads_by_conflicted_path
                    .insert(path.clone(), heads.clone());
            }
        }

        // Clear state for paths that are no longer conflicted and for which the merge heads have changed
        self.merge_heads_by_conflicted_path
            .retain(|path, old_merge_heads| {
                let keep = current_conflicted_paths.contains(path)
                    || (old_merge_heads == &heads
                        && old_merge_heads.iter().any(|head| head.is_some()));
                if !keep {
                    conflicts_changed = true;
                }
                keep
            });

        conflicts_changed
    }
}

impl Repository {
    pub fn is_trusted(&self) -> bool {
        // The worker awaits its own shared state. Poll this wrapper too, so
        // auto-fetch does not depend on a manual operation initializing it first.
        match self.repository_state.clone().now_or_never() {
            Some(Ok(RepositoryState::Local(state))) => state.backend.is_trusted(),
            _ => false,
        }
    }

    pub fn snapshot(&self) -> RepositorySnapshot {
        self.snapshot.clone()
    }

    pub fn pending_ops(&self) -> impl Iterator<Item = PendingOps> + '_ {
        self.pending_ops.iter().cloned()
    }

    pub fn pending_ops_summary(&self) -> PathSummary<PendingOpsSummary> {
        self.pending_ops.summary().clone()
    }

    pub fn pending_ops_for_path(&self, path: &RepoPath) -> Option<PendingOps> {
        self.pending_ops
            .get(&PathKey(path.as_ref().clone()), ())
            .cloned()
    }

    fn respawn_local_worker(
        &mut self,
        project_environment: WeakEntity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        is_trusted: bool,
        cx: &mut Context<Self>,
    ) {
        let work_directory_abs_path = self.snapshot.work_directory_abs_path.clone();
        let dot_git_abs_path = self.snapshot.dot_git_abs_path.clone();

        let state = cx
            .spawn(async move |_, cx| {
                LocalRepositoryState::new(
                    work_directory_abs_path,
                    dot_git_abs_path,
                    project_environment,
                    fs,
                    is_trusted,
                    cx,
                )
                .await
                .map_err(|err| format!("{err:#}"))
            })
            .shared();
        self.job_sender.close_channel();
        self._worker_task = Task::ready(());
        // Loads queued on the old worker are canceled with it, so later loads need a new job.
        self.pending_diff_base_loads = Default::default();
        self.active_jobs.clear();
        self.job_debug_queue
            .mark_unfinished_complete(job_debug_queue::CompletedJobStatus::Skipped);
        cx.notify();

        let (job_sender, worker_task) = Repository::spawn_local_git_worker(state.clone(), cx);
        self.job_sender = job_sender;
        self._worker_task = worker_task;
        self.repository_state = cx
            .spawn(async move |_, _| {
                let state = state.await?;
                Ok(RepositoryState::Local(state))
            })
            .shared();
    }

    fn reinitialize_local_backend(
        &mut self,
        work_directory_abs_path: Arc<Path>,
        dot_git_abs_path: Arc<Path>,
        repository_dir_abs_path: Arc<Path>,
        common_dir_abs_path: Arc<Path>,
        project_environment: WeakEntity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        is_trusted: bool,
        cx: &mut Context<Self>,
    ) {
        self.snapshot.work_directory_abs_path = work_directory_abs_path;
        self.snapshot.dot_git_abs_path = dot_git_abs_path;
        self.snapshot.repository_dir_abs_path = repository_dir_abs_path;
        self.snapshot.common_dir_abs_path = common_dir_abs_path;
        self.respawn_local_worker(project_environment, fs, is_trusted, cx);
    }

    fn local(
        id: RepositoryId,
        work_directory_abs_path: Arc<Path>,
        repository_dir_abs_path: Arc<Path>,
        common_dir_abs_path: Arc<Path>,
        dot_git_abs_path: Arc<Path>,
        project_environment: WeakEntity<ProjectEnvironment>,
        fs: Arc<dyn Fs>,
        is_trusted: bool,
        git_store: WeakEntity<GitStore>,
        object_read_limiter: Arc<Semaphore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = RepositorySnapshot::empty(
            id,
            work_directory_abs_path,
            Some(repository_dir_abs_path),
            Some(dot_git_abs_path),
            Some(common_dir_abs_path),
            PathStyle::local(),
        );

        cx.observe_global::<SettingsStore>(|this: &mut Self, cx| {
            this.restart_auto_fetch_timer(cx);
        })
        .detach();

        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            weak.update(cx, |this, cx| {
                this.restart_auto_fetch_timer(cx);
            })
            .ok();
        });

        let mut repo = Repository {
            this: cx.weak_entity(),
            git_store,
            object_read_limiter,
            snapshot,
            unshallow_state: UnshallowState::default(),
            pending_ops: Default::default(),
            repository_state: Task::ready(Err("not yet initialized".into())).shared(),
            _worker_task: Task::ready(()),
            commit_message_buffer: None,
            askpass_delegates: Default::default(),
            paths_needing_status_update: Default::default(),
            latest_askpass_id: 0,
            job_sender: mpsc::unbounded().0,
            job_id: 0,
            pending_diff_base_loads: Default::default(),
            active_jobs: Default::default(),
            job_debug_queue: job_debug_queue::GitJobDebugQueue::new(),
            initial_graph_data: Default::default(),
            commit_data: Default::default(),
            commit_data_handler: CommitDataHandlerState::Closed,
            auto_fetch: AutoFetchState::default(),
        };
        repo.respawn_local_worker(project_environment, fs, is_trusted, cx);
        cx.subscribe_self(Self::handle_subscribe_self).detach();
        repo
    }

    fn remote(
        id: RepositoryId,
        work_directory_abs_path: Arc<Path>,
        repository_dir_abs_path: Option<Arc<Path>>,
        common_dir_abs_path: Option<Arc<Path>>,
        path_style: PathStyle,
        project_id: ProjectId,
        client: AnyProtoClient,
        git_store: WeakEntity<GitStore>,
        object_read_limiter: Arc<Semaphore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = RepositorySnapshot::empty(
            id,
            work_directory_abs_path,
            repository_dir_abs_path,
            None,
            common_dir_abs_path,
            path_style,
        );

        let repository_state = RemoteRepositoryState { project_id, client };
        let (job_sender, worker_task) = Self::spawn_remote_git_worker(repository_state.clone(), cx);
        let repository_state = Task::ready(Ok(RepositoryState::Remote(repository_state))).shared();
        cx.subscribe_self(Self::handle_subscribe_self).detach();

        Self {
            this: cx.weak_entity(),
            snapshot,
            unshallow_state: UnshallowState::default(),
            commit_message_buffer: None,
            git_store,
            object_read_limiter,
            pending_ops: Default::default(),
            paths_needing_status_update: Default::default(),
            job_sender,
            _worker_task: worker_task,
            repository_state,
            askpass_delegates: Default::default(),
            latest_askpass_id: 0,
            active_jobs: Default::default(),
            job_debug_queue: job_debug_queue::GitJobDebugQueue::new(),
            job_id: 0,
            pending_diff_base_loads: Default::default(),
            initial_graph_data: Default::default(),
            commit_data: Default::default(),
            commit_data_handler: CommitDataHandlerState::Closed,
            auto_fetch: AutoFetchState::default(),
        }
    }

    fn handle_subscribe_self(&mut self, event: &RepositoryEvent, _: &mut Context<Self>) {
        // scan id greater than 2 means the initial snapshot was calculated,
        // otherwise we don't need to refresh the graph state
        match event {
            RepositoryEvent::HeadChanged | RepositoryEvent::BranchListChanged => {
                if self.scan_id > 2 {
                    self.initial_graph_data.clear();
                }
            }
            // Tags are only changed by explicit user actions, never during the initial scan.
            RepositoryEvent::TagsChanged => {
                self.initial_graph_data.clear();
            }
            RepositoryEvent::StashEntriesChanged => {
                if self.scan_id > 2 {
                    self.initial_graph_data
                        .retain(|(log_source, _), _| *log_source != LogSource::All);
                }
            }
            _ => {}
        }
    }

    pub fn git_store(&self) -> Option<Entity<GitStore>> {
        self.git_store.upgrade()
    }

    fn reload_buffer_diff_bases(&mut self, cx: &mut Context<Self>) {
        let this = cx.weak_entity();
        let git_store = self.git_store.clone();
        let _ = self.send_keyed_job(
            "reload_buffer_diff_bases",
            Some(GitJobKey::ReloadBufferDiffBases),
            None,
            |state, mut cx| async move {
                let RepositoryState::Local(LocalRepositoryState { backend, .. }) = state else {
                    log::error!("tried to recompute diffs for a non-local repository");
                    return Ok(());
                };

                let Some(this) = this.upgrade() else {
                    return Ok(());
                };

                let repo_diff_state_updates = this.update(&mut cx, |this, cx| {
                    git_store.update(cx, |git_store, cx| {
                        git_store
                            .diffs
                            .iter()
                            .filter_map(|(buffer_id, diff_state)| {
                                let buffer_store = git_store.buffer_store.read(cx);
                                let buffer = buffer_store.get(*buffer_id)?;
                                let file = File::from_dyn(buffer.read(cx).file())?;
                                let abs_path = file.worktree.read(cx).absolutize(&file.path);
                                let repo_path = this.abs_path_to_repo_path(&abs_path)?;
                                let is_symlink = GitStore::file_is_symlink(file, cx);
                                log::debug!(
                                    "start reload diff bases for repo path {}",
                                    repo_path.as_unix_str()
                                );
                                diff_state.update(cx, |diff_state, _| {
                                    let has_unstaged_diff = diff_state
                                        .unstaged_diff
                                        .as_ref()
                                        .is_some_and(|diff| diff.is_upgradable());
                                    let has_staged_diff = diff_state
                                        .staged_diff
                                        .as_ref()
                                        .is_some_and(|(diff, _)| diff.is_upgradable());
                                    let has_uncommitted_diff = diff_state
                                        .uncommitted_diff
                                        .as_ref()
                                        .is_some_and(|set| set.is_upgradable());

                                    Some((
                                        buffer,
                                        repo_path,
                                        is_symlink,
                                        (has_unstaged_diff || has_staged_diff)
                                            .then(|| diff_state.index_text.clone()),
                                        (has_staged_diff || has_uncommitted_diff)
                                            .then(|| diff_state.head_text.clone()),
                                    ))
                                })
                            })
                            .collect::<Vec<_>>()
                    })
                })?;

                let buffer_diff_base_changes = cx
                    .background_spawn(async move {
                        let mut revision_groups = Vec::new();
                        for (_, repo_path, is_symlink, current_index_text, current_head_text) in
                            &repo_diff_state_updates
                        {
                            let mut revisions = Vec::new();
                            if current_index_text.is_some() && !*is_symlink {
                                revisions.push(format!(":{}", repo_path.as_unix_str()));
                            }
                            if current_head_text.is_some() && !*is_symlink {
                                revisions.push(format!("HEAD:{}", repo_path.as_unix_str()));
                            }
                            revision_groups.push(revisions);
                        }
                        let loaded_groups =
                            load_revision_groups(backend.as_ref(), revision_groups).await;

                        let mut changes = Vec::new();
                        for (
                            (buffer, _, is_symlink, current_index_text, current_head_text),
                            loaded_revisions,
                        ) in repo_diff_state_updates.iter().zip(loaded_groups)
                        {
                            // A buffer whose texts fail to load keeps its current diff bases.
                            let Some(loaded_revisions) = loaded_revisions.log_err() else {
                                changes.push((buffer.clone(), None));
                                continue;
                            };
                            let mut loaded_revisions = loaded_revisions.into_iter();
                            let index_text = (current_index_text.is_some() && !*is_symlink)
                                .then(|| loaded_revisions.next().flatten())
                                .flatten()
                                .and_then(|bytes| decode_git_text(bytes).log_err());

                            let head_text = (current_head_text.is_some() && !*is_symlink)
                                .then(|| loaded_revisions.next().flatten())
                                .flatten()
                                .and_then(|bytes| decode_git_text(bytes).log_err());

                            let change =
                                match (current_index_text.as_ref(), current_head_text.as_ref()) {
                                    (Some(current_index), Some(current_head)) => {
                                        let index_changed =
                                            index_text.as_deref() != current_index.as_deref();
                                        let head_changed =
                                            head_text.as_deref() != current_head.as_deref();
                                        if index_changed && head_changed {
                                            if index_text == head_text {
                                                Some(DiffBasesChange::SetBoth(head_text))
                                            } else {
                                                Some(DiffBasesChange::SetEach {
                                                    index: index_text,
                                                    head: head_text,
                                                })
                                            }
                                        } else if index_changed {
                                            Some(DiffBasesChange::SetIndex(index_text))
                                        } else if head_changed {
                                            Some(DiffBasesChange::SetHead(head_text))
                                        } else {
                                            None
                                        }
                                    }
                                    (Some(current_index), None) => {
                                        let index_changed =
                                            index_text.as_deref() != current_index.as_deref();
                                        index_changed
                                            .then_some(DiffBasesChange::SetIndex(index_text))
                                    }
                                    (None, Some(current_head)) => {
                                        let head_changed =
                                            head_text.as_deref() != current_head.as_deref();
                                        head_changed.then_some(DiffBasesChange::SetHead(head_text))
                                    }
                                    (None, None) => None,
                                };

                            changes.push((buffer.clone(), change))
                        }
                        changes
                    })
                    .await;

                git_store.update(&mut cx, |git_store, cx| {
                    for (buffer, diff_bases_change) in buffer_diff_base_changes {
                        let buffer_snapshot = buffer.read(cx).text_snapshot();
                        let buffer_id = buffer_snapshot.remote_id();
                        let Some(diff_state) = git_store.diffs.get(&buffer_id) else {
                            continue;
                        };

                        let downstream_client = git_store.downstream_client();
                        diff_state.update(cx, |diff_state, cx| {
                            use proto::update_diff_bases::Mode;

                            if let Some((client, project_id)) = downstream_client {
                                let (staged_text, committed_text, mode) =
                                    match diff_bases_change.clone() {
                                        Some(DiffBasesChange::SetIndex(index)) => {
                                            (index, None, Mode::IndexOnly)
                                        }
                                        Some(DiffBasesChange::SetHead(head)) => {
                                            (None, head, Mode::HeadOnly)
                                        }
                                        Some(DiffBasesChange::SetEach { index, head }) => {
                                            (index, head, Mode::IndexAndHead)
                                        }
                                        Some(DiffBasesChange::SetBoth(text)) => {
                                            (None, text, Mode::IndexMatchesHead)
                                        }
                                        None => (None, None, Mode::Unchanged),
                                    };
                                client
                                    .send(proto::UpdateDiffBases {
                                        project_id: project_id.to_proto(),
                                        buffer_id: buffer_id.to_proto(),
                                        staged_text,
                                        committed_text,
                                        mode: mode as i32,
                                    })
                                    .log_err();
                            }

                            diff_state.diff_bases_changed(buffer_snapshot, diff_bases_change, cx);
                        });
                    }
                })
            },
        );
    }

    pub fn send_job<F, Fut, R>(
        &mut self,
        description: &'static str,
        status: Option<SharedString>,
        job: F,
    ) -> oneshot::Receiver<R>
    where
        F: FnOnce(RepositoryState, AsyncApp) -> Fut + 'static,
        Fut: Future<Output = R> + 'static,
        R: Send + 'static,
    {
        self.send_keyed_job(description, None, status, job)
    }

    fn send_keyed_job<F, Fut, R>(
        &mut self,
        description: &'static str,
        key: Option<GitJobKey>,
        status: Option<SharedString>,
        job: F,
    ) -> oneshot::Receiver<R>
    where
        F: FnOnce(RepositoryState, AsyncApp) -> Fut + 'static,
        Fut: Future<Output = R> + 'static,
        R: Send + 'static,
    {
        let (result_tx, result_rx) = futures::channel::oneshot::channel();
        let job_id = post_inc(&mut self.job_id);
        let this = self.this.clone();

        let key_label = key.as_ref().map(format_job_key);
        self.job_debug_queue.add(job_id, description, key_label);

        self.job_sender
            .unbounded_send(GitJob {
                id: job_id,
                key,
                job: Box::new(move |state, cx: &mut AsyncApp| {
                    let job = job(state, cx.clone());
                    cx.spawn(async move |cx| {
                        this.update(cx, |this, cx| {
                            this.job_debug_queue.mark_running(job_id);
                            if let Some(s) = status {
                                this.active_jobs.insert(
                                    job_id,
                                    JobInfo {
                                        start: Instant::now(),
                                        message: s,
                                    },
                                );
                            }
                            cx.notify();
                        })
                        .ok();

                        let result = job.await;

                        this.update(cx, |this, cx| {
                            this.job_debug_queue.mark_complete(
                                job_id,
                                job_debug_queue::CompletedJobStatus::Finished,
                            );
                            this.active_jobs.remove(&job_id);
                            cx.notify();
                        })
                        .ok();

                        result_tx.send(result).ok();
                    })
                }),
            })
            .ok();
        result_rx
    }

    pub fn set_as_active_repository(&self, cx: &mut Context<Self>) {
        let Some(git_store) = self.git_store.upgrade() else {
            return;
        };
        let entity = cx.entity();
        git_store.update(cx, |git_store, cx| {
            let Some((&id, _)) = git_store
                .repositories
                .iter()
                .find(|(_, handle)| *handle == &entity)
            else {
                return;
            };
            git_store.active_repo_id = Some(id);
            cx.emit(GitStoreEvent::ActiveRepositoryChanged(Some(id)));
        });
    }

    pub fn cached_status(&self) -> impl '_ + Iterator<Item = StatusEntry> {
        self.snapshot.status()
    }

    pub fn cached_stash(&self) -> GitStash {
        self.snapshot.stash_entries.clone()
    }

    pub fn repo_path_to_project_path(&self, path: &RepoPath, cx: &App) -> Option<ProjectPath> {
        let git_store = self.git_store.upgrade()?;
        let worktree_store = git_store.read(cx).worktree_store.read(cx);
        let abs_path = self.snapshot.repo_path_to_abs_path(path);
        let abs_path = SanitizedPath::new(&abs_path);
        let (worktree, relative_path) = worktree_store.find_worktree(abs_path, cx)?;
        Some(ProjectPath {
            worktree_id: worktree.read(cx).id(),
            path: relative_path,
        })
    }

    pub fn project_path_to_repo_path(&self, path: &ProjectPath, cx: &App) -> Option<RepoPath> {
        let git_store = self.git_store.upgrade()?;
        let worktree_store = git_store.read(cx).worktree_store.read(cx);
        let abs_path = worktree_store.absolutize(path, cx)?;
        self.snapshot.abs_path_to_repo_path(&abs_path)
    }

    pub fn commit_message_buffer(&self) -> Option<&Entity<Buffer>> {
        self.commit_message_buffer.as_ref()
    }

    pub fn open_commit_buffer(
        &mut self,
        languages: Option<Arc<LanguageRegistry>>,
        buffer_store: Entity<BufferStore>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Option<Entity<Buffer>>>> {
        let id = self.id;
        if let Some(buffer) = self.commit_message_buffer.clone() {
            return Task::ready(Ok(Some(buffer)));
        }
        let this = cx.weak_entity();

        let rx = self.send_job(
            "open_commit_buffer",
            None,
            move |state, mut cx| async move {
                let Some(this) = this.upgrade() else {
                    bail!("git store was dropped");
                };
                match state {
                    RepositoryState::Local(..) => {
                        this.update(&mut cx, |_, cx| {
                            Self::open_local_commit_buffer(languages, buffer_store, cx)
                        })
                        .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let request = client.request(proto::OpenCommitMessageBuffer {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                        });
                        let response = request.await.context("requesting to open commit buffer")?;
                        let buffer_id = BufferId::new(response.buffer_id)?;
                        let buffer = buffer_store
                            .update(&mut cx, |buffer_store, cx| {
                                buffer_store.wait_for_remote_buffer(buffer_id, cx)
                            })
                            .await?;
                        if let Some(language_registry) = languages {
                            let git_commit_language =
                                language_registry.language_for_name("Git Commit").await?;
                            buffer.update(&mut cx, |buffer, cx| {
                                buffer.set_language(Some(git_commit_language), cx);
                            });
                        }
                        this.update(&mut cx, |this, _| {
                            this.commit_message_buffer = Some(buffer.clone());
                        });
                        Ok(buffer)
                    }
                }
            },
        );

        cx.background_spawn(async move { rx.await.map_or(Ok(None), |buffer| buffer.map(Some)) })
    }

    fn open_local_commit_buffer(
        language_registry: Option<Arc<LanguageRegistry>>,
        buffer_store: Entity<BufferStore>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<Buffer>>> {
        cx.spawn(async move |repository, cx| {
            let git_commit_language = match language_registry {
                Some(language_registry) => {
                    Some(language_registry.language_for_name("Git Commit").await?)
                }
                None => None,
            };
            let buffer = buffer_store
                .update(cx, |buffer_store, cx| {
                    buffer_store.create_buffer(git_commit_language, false, cx)
                })
                .await?;

            repository.update(cx, |repository, _| {
                repository.commit_message_buffer = Some(buffer.clone());
            })?;
            Ok(buffer)
        })
    }

    /// Restores `paths` in the working tree.
    ///
    /// With `Some(commit)`, the index and working tree are reset to that commit,
    /// discarding staged and unstaged changes. With `None`, only the working tree
    /// is restored from the index, so staged changes are kept.
    pub fn checkout_files(
        &mut self,
        commit: Option<&str>,
        paths: Vec<RepoPath>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let commit = commit.map(str::to_string);
        let id = self.id;
        let (git_status, description) = match &commit {
            Some(commit) => (
                pending_op::GitStatus::Reverted,
                format!("git checkout {commit}"),
            ),
            None => (
                pending_op::GitStatus::RevertedUnstaged,
                "git checkout".to_string(),
            ),
        };

        self.spawn_job_with_tracking(paths.clone(), git_status, cx, async move |this, cx| {
            this.update(cx, |this, _cx| {
                this.send_job(
                    "checkout_files",
                    Some(description.into()),
                    move |git_repo, _| async move {
                        match git_repo {
                            RepositoryState::Local(LocalRepositoryState {
                                backend,
                                environment,
                                ..
                            }) => {
                                backend
                                    .checkout_files(commit, paths, environment.clone())
                                    .await
                            }
                            RepositoryState::Remote(RemoteRepositoryState {
                                project_id,
                                client,
                            }) => {
                                client
                                    .request(proto::GitCheckoutFiles {
                                        project_id: project_id.0,
                                        repository_id: id.to_proto(),
                                        commit: commit.unwrap_or_default(),
                                        paths: paths
                                            .into_iter()
                                            .map(|p| p.as_unix_str().to_owned())
                                            .collect(),
                                    })
                                    .await?;

                                Ok(())
                            }
                        }
                    },
                )
            })?
            .await?
        })
    }

    pub fn reset(
        &mut self,
        commit: String,
        reset_mode: ResetMode,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;

        let receiver = self.send_job("reset", None, move |git_repo, _| async move {
            match git_repo {
                RepositoryState::Local(LocalRepositoryState {
                    backend,
                    environment,
                    ..
                }) => backend.reset(commit, reset_mode, environment).await,
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    client
                        .request(proto::GitReset {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            commit,
                            mode: match reset_mode {
                                ResetMode::Soft => git_reset::ResetMode::Soft.into(),
                                ResetMode::Mixed => git_reset::ResetMode::Mixed.into(),
                            },
                        })
                        .await?;

                    Ok(())
                }
            }
        });

        let scan_updates_tx =
            self.git_store()
                .and_then(|git_store| match &git_store.read(cx).state {
                    GitStoreState::Local { downstream, .. } => Some(
                        downstream
                            .as_ref()
                            .map(|downstream| downstream.updates_tx.clone()),
                    ),
                    _ => None,
                });
        if let Some(updates_tx) = scan_updates_tx {
            self.schedule_scan(updates_tx, cx);
        }

        receiver
    }

    pub fn show(&mut self, commit: String) -> oneshot::Receiver<Result<CommitDetails>> {
        let id = self.id;
        self.send_job("show", None, move |state, _cx| {
            Self::show_internal(state, id, commit)
        })
    }

    pub fn show_commit(&self, sha: String, cx: &App) -> Task<Result<CommitDetails>> {
        let id = self.id;
        let repository_state = self.repository_state.clone();
        let object_read_limiter = self.object_read_limiter.clone();
        cx.background_spawn(async move {
            let _permit = object_read_limiter.acquire_arc().await;
            let state = repository_state.await.map_err(|err| anyhow::anyhow!(err))?;
            Self::show_internal(state, id, sha).await
        })
    }

    async fn show_internal(
        state: RepositoryState,
        id: RepositoryId,
        commit: String,
    ) -> Result<CommitDetails> {
        match state {
            RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                backend.show(commit).await
            }
            RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                let resp = client
                    .request(proto::GitShow {
                        project_id: project_id.0,
                        repository_id: id.to_proto(),
                        commit,
                    })
                    .await?;

                Ok(CommitDetails {
                    sha: resp.sha.into(),
                    message: resp.message.into(),
                    commit_timestamp: resp.commit_timestamp,
                    author_email: resp.author_email.into(),
                    author_name: resp.author_name.into(),
                })
            }
        }
    }

    pub fn load_commit_diff(
        &self,
        commit: String,
        ignore_shallow_boundary: bool,
        cx: &App,
    ) -> Task<Result<CommitDiff>> {
        let id = self.id;
        let repository_state = self.repository_state.clone();
        let object_read_limiter = self.object_read_limiter.clone();
        cx.spawn(async move |cx| {
            let _permit = object_read_limiter.acquire_arc().await;
            match repository_state.await.map_err(|err| anyhow::anyhow!(err))? {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => backend
                    .load_commit(commit, ignore_shallow_boundary, cx.clone())
                    .await
                    .map(decode_commit_diff),
                RepositoryState::Remote(RemoteRepositoryState {
                    client, project_id, ..
                }) => {
                    let response = client
                        .request(proto::LoadCommitDiff {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            commit,
                            ignore_shallow_boundary,
                        })
                        .await?;
                    Ok(CommitDiff {
                        files: response
                            .files
                            .into_iter()
                            .map(|file| {
                                Ok(CommitFile {
                                    path: RepoPath::from_proto(&file.path)?,
                                    old_text: file.old_text,
                                    new_text: file.new_text,
                                    is_binary: file.is_binary,
                                })
                            })
                            .collect::<Result<Vec<_>>>()?,
                        is_shallow_boundary: response.is_shallow_boundary,
                    })
                }
            }
        })
    }

    pub fn file_history_changed_files(
        &mut self,
        paths: Vec<RepoPath>,
        commit_limit: usize,
    ) -> oneshot::Receiver<Result<Vec<FileHistoryChangedFileSets>>> {
        self.send_job(
            "file_history_changed_files",
            None,
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend
                            .file_history_changed_files(paths, commit_limit)
                            .await
                    }
                    RepositoryState::Remote(_) => {
                        anyhow::bail!("file history changed files is only supported locally")
                    }
                }
            },
        )
    }

    pub fn get_graph_data(
        &self,
        log_source: LogSource,
        log_order: LogOrder,
    ) -> Option<&InitialGitGraphData> {
        self.initial_graph_data.get(&(log_source, log_order))
    }

    pub fn search_commits(
        &mut self,
        log_source: LogSource,
        search_args: SearchCommitArgs,
        request_tx: async_channel::Sender<Oid>,
        cx: &mut Context<Self>,
    ) {
        let repository_state = self.repository_state.clone();
        let repository_id = self.id;

        cx.background_spawn(async move {
            let repo_state = repository_state.await;

            match repo_state {
                Ok(RepositoryState::Local(LocalRepositoryState { backend, .. })) => {
                    backend
                        .search_commits(log_source, search_args, request_tx)
                        .await
                        .log_err();
                }

                Ok(RepositoryState::Remote(RemoteRepositoryState { client, project_id })) => {
                    let result = client
                        .request_stream(proto::SearchCommits {
                            project_id: project_id.to_proto(),
                            repository_id: repository_id.to_proto(),
                            log_source: Some(log_source_to_proto(&log_source)),
                            query: search_args.query.to_string(),
                            case_sensitive: search_args.case_sensitive,
                        })
                        .await;

                    let mut stream = match result {
                        Ok(stream) => stream,
                        Err(error) => {
                            log::error!("failed to search commits remotely: {error:?}");
                            return;
                        }
                    };

                    while let Some(response) = stream.next().await {
                        let response = match response {
                            Ok(response) => response,
                            Err(error) => {
                                log::error!(
                                    "failed to receive remote commit search results: {error:?}"
                                );
                                return;
                            }
                        };

                        for sha in &response.shas {
                            let Ok(oid) = Oid::from_str(sha) else {
                                return;
                            };
                            if request_tx.send(oid).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                Err(error) => {
                    log::error!("failed to get repository state for commit search: {error}");
                }
            };
        })
        .detach();
    }

    pub fn graph_data(
        &mut self,
        log_source: LogSource,
        log_order: LogOrder,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> GraphDataResponse<'_> {
        let initial_commit_data = self
            .initial_graph_data
            .entry((log_source.clone(), log_order))
            .or_insert_with(|| {
                let state = self.repository_state.clone();
                let log_source = log_source.clone();

                let fetch_task = cx.spawn(async move |repository, cx| {
                    let state = state.await;
                    let result = match state {
                        Ok(RepositoryState::Local(LocalRepositoryState { backend, .. })) => {
                            Self::local_git_graph_data(
                                repository.clone(),
                                backend,
                                log_source.clone(),
                                log_order,
                                cx,
                            )
                            .await
                        }
                        Ok(RepositoryState::Remote(remote)) => {
                            Self::remote_git_graph_data(
                                repository.clone(),
                                remote,
                                log_source.clone(),
                                log_order,
                                cx,
                            )
                            .await
                        }
                        Err(e) => Err(SharedString::from(e)),
                    };

                    repository
                        .update(cx, |repository, cx| {
                            if let Some(data) = repository
                                .initial_graph_data
                                .get_mut(&(log_source.clone(), log_order))
                            {
                                match &result {
                                    Ok(()) => {
                                        cx.emit(RepositoryEvent::GraphEvent(
                                            (log_source.clone(), log_order),
                                            GitGraphEvent::FullyLoaded,
                                        ));
                                    }
                                    Err(fetch_task_error) => {
                                        data.subscribers.retain(|sender| {
                                            sender.try_send(Err(fetch_task_error.clone())).is_ok()
                                        });
                                        data.error = Some(fetch_task_error.clone());
                                        cx.emit(RepositoryEvent::GraphEvent(
                                            (log_source.clone(), log_order),
                                            GitGraphEvent::LoadingError,
                                        ));
                                    }
                                }
                                data.subscribers.clear();
                            } else {
                                debug_panic!(
                                    "This task would be dropped if this entry doesn't exist"
                                );
                            }
                        })
                        .log_err();
                });

                InitialGitGraphData {
                    fetch_task,
                    error: None,
                    commit_data: Vec::new(),
                    commit_oid_to_index: HashMap::default(),
                    subscribers: Vec::new(),
                }
            });

        let max_start = initial_commit_data.commit_data.len().saturating_sub(1);
        let max_end = initial_commit_data.commit_data.len();

        GraphDataResponse {
            commits: &initial_commit_data.commit_data
                [range.start.min(max_start)..range.end.min(max_end)],
            is_loading: !initial_commit_data.fetch_task.is_ready(),
            error: initial_commit_data.error.clone(),
        }
    }

    async fn append_initial_graph_commits(
        this: &WeakEntity<Self>,
        graph_data_key: &(LogSource, LogOrder),
        initial_graph_commit_data: Vec<Arc<InitialGraphCommitData>>,
        cx: &mut AsyncApp,
    ) {
        this.update(cx, |repository, cx| {
            let graph_data = repository
                .initial_graph_data
                .entry(graph_data_key.clone())
                .and_modify(|graph_data| {
                    graph_data.subscribers.retain(|sender| {
                        sender
                            .try_send(Ok(initial_graph_commit_data.clone()))
                            .is_ok()
                    });

                    for commit_data in initial_graph_commit_data {
                        graph_data
                            .commit_oid_to_index
                            .insert(commit_data.sha, graph_data.commit_data.len());
                        graph_data.commit_data.push(commit_data);
                    }
                    cx.emit(RepositoryEvent::GraphEvent(
                        graph_data_key.clone(),
                        GitGraphEvent::CountUpdated(graph_data.commit_data.len()),
                    ));
                });

            match &graph_data {
                Entry::Occupied(_) => {}
                Entry::Vacant(_) => {
                    debug_panic!("This task should be dropped if data doesn't exist");
                }
            }
        })
        .log_err();
    }

    async fn local_git_graph_data(
        this: WeakEntity<Self>,
        backend: Arc<dyn GitRepository>,
        log_source: LogSource,
        log_order: LogOrder,
        cx: &mut AsyncApp,
    ) -> Result<(), SharedString> {
        let (request_tx, request_rx) =
            async_channel::unbounded::<Vec<Arc<InitialGraphCommitData>>>();

        let task = cx.background_executor().spawn({
            let log_source = log_source.clone();
            async move {
                backend
                    .initial_graph_data(log_source, log_order, request_tx)
                    .await
                    .map_err(|err| SharedString::from(err.to_string()))
            }
        });

        let graph_data_key = (log_source, log_order);

        while let Ok(initial_graph_commit_data) = request_rx.recv().await {
            Self::append_initial_graph_commits(
                &this,
                &graph_data_key,
                initial_graph_commit_data,
                cx,
            )
            .await;
        }

        task.await?;
        Ok(())
    }

    async fn remote_git_graph_data(
        this: WeakEntity<Self>,
        remote: RemoteRepositoryState,
        log_source: LogSource,
        log_order: LogOrder,
        cx: &mut AsyncApp,
    ) -> Result<(), SharedString> {
        let repository_id = this
            .update(cx, |repository, _| repository.id)
            .map_err(|err| SharedString::from(err.to_string()))?;
        let graph_data_key = (log_source.clone(), log_order);
        let mut response = remote
            .client
            .request_stream(proto::GetInitialGraphData {
                project_id: remote.project_id.to_proto(),
                repository_id: repository_id.to_proto(),
                log_source: Some(log_source_to_proto(&log_source)),
                log_order: log_order_to_proto(log_order),
            })
            .await
            .map_err(|err| SharedString::from(err.to_string()))?;

        while let Some(response) = response.next().await {
            let response = response.map_err(|err| SharedString::from(err.to_string()))?;
            let commits = response
                .commits
                .into_iter()
                .map(initial_graph_commit_from_proto)
                .collect::<Result<Vec<_>>>()
                .map_err(|err| SharedString::from(err.to_string()))?;
            Self::append_initial_graph_commits(&this, &graph_data_key, commits, cx).await;
        }

        Ok(())
    }

    pub fn fetch_commit_data(
        &mut self,
        sha: Oid,
        await_result: bool,
        cx: &mut Context<Self>,
    ) -> &CommitDataState {
        if self.commit_data.contains_key(&sha) {
            let data = &self.commit_data[&sha];

            if let CommitDataState::Loading(None) = data
                && await_result
            {
                let (tx, rx) = oneshot::channel();
                self.commit_data
                    .insert(sha, CommitDataState::Loading(Some(rx.shared())));

                let handler = self.get_handler(cx);
                handler.completion_senders.insert(sha, tx);
            }

            return &self.commit_data[&sha];
        }

        let (state, completer) = if await_result {
            let (tx, rx) = oneshot::channel();
            (CommitDataState::Loading(Some(rx.shared())), Some(tx))
        } else {
            (CommitDataState::Loading(None), None)
        };

        self.commit_data.insert(sha, state);

        let handler = self.get_handler(cx);
        if let Some(tx) = completer {
            handler.completion_senders.insert(sha, tx);
        }
        let mut has_failed = false;
        if handler.commit_data_request.try_send(sha).is_ok() {
            handler.pending_requests.insert(sha);
        } else {
            has_failed = true;
            handler.completion_senders.remove(&sha);
            debug_assert!(
                matches!(
                    self.commit_data.remove(&sha),
                    Some(CommitDataState::Loading(_))
                ),
                "Commit data should still be loading when enqueueing the request fails"
            );
        }

        &self.commit_data.get(&sha).unwrap_or_else(|| {
            debug_assert!(!has_failed, "This should always be inserted");
            &CommitDataState::Loading(None)
        })
    }

    fn get_handler(&mut self, cx: &mut Context<Self>) -> &mut CommitDataHandler {
        if matches!(self.commit_data_handler, CommitDataHandlerState::Closed) {
            self.commit_data_handler =
                CommitDataHandlerState::Open(self.open_commit_data_handler(cx));
        }

        match &mut self.commit_data_handler {
            CommitDataHandlerState::Open(handler) => handler,
            CommitDataHandlerState::Closed => unreachable!(),
        }
    }

    fn open_commit_data_handler(&self, cx: &Context<Self>) -> CommitDataHandler {
        let state = self.repository_state.clone();
        let (result_tx, result_rx) = async_channel::bounded::<(Oid, CommitData)>(64);
        let (request_tx, request_rx) = async_channel::unbounded::<Oid>();

        let foreground_task = cx.spawn(async move |this, cx| {
            while let Ok((sha, commit_data)) = result_rx.recv().await {
                let result = this.update(cx, |this, cx| {
                    let data = Arc::new(commit_data);

                    if let CommitDataHandlerState::Open(handler) = &mut this.commit_data_handler {
                        handler.pending_requests.remove(&sha);
                        if let Some(completion_sender) = handler.completion_senders.remove(&sha) {
                            completion_sender.send(data.clone()).ok();
                        }
                    } else {
                        debug_panic!("The handler state has to be open for this task to exist");
                    }

                    let old_value = this.commit_data.insert(sha, CommitDataState::Loaded(data));
                    debug_assert!(
                        !matches!(old_value, Some(CommitDataState::Loaded(_))),
                        "We should never overwrite commit data"
                    );

                    cx.notify();
                });
                if result.is_err() {
                    break;
                }
            }

            this.update(cx, |this, _cx| {
                let CommitDataHandlerState::Open(handler) = std::mem::replace(
                    &mut this.commit_data_handler,
                    CommitDataHandlerState::Closed,
                ) else {
                    debug_panic!("The handler state has to be open for this task to exist");
                    return;
                };

                for sha in handler.pending_requests {
                    this.commit_data.remove(&sha);
                }
            })
            .ok();
        });

        let request_tx_for_handler = request_tx;
        let repository_id = self.id;
        let background_executor = cx.background_executor().clone();

        cx.background_spawn(async move {
            match state.await {
                Ok(RepositoryState::Local(LocalRepositoryState { backend, .. })) => {
                    Self::local_commit_data_reader(
                        backend,
                        request_rx,
                        result_tx,
                        background_executor,
                    )
                    .await;
                }
                Ok(RepositoryState::Remote(RemoteRepositoryState { project_id, client })) => {
                    Self::remote_commit_data_reader(
                        project_id,
                        client,
                        repository_id,
                        request_rx,
                        result_tx,
                        background_executor,
                    )
                    .await;
                }
                Err(error) => {
                    log::error!("failed to get repository state: {error}");
                    return;
                }
            };
        })
        .detach();

        CommitDataHandler {
            _task: foreground_task,
            commit_data_request: request_tx_for_handler,
            completion_senders: HashMap::default(),
            pending_requests: HashSet::default(),
        }
    }

    async fn local_commit_data_reader(
        backend: Arc<dyn GitRepository>,
        request_rx: smol::channel::Receiver<Oid>,
        result_tx: smol::channel::Sender<(Oid, CommitData)>,
        background_executor: BackgroundExecutor,
    ) {
        async fn receive_commit_data_request(
            request_rx: &smol::channel::Receiver<Oid>,
        ) -> Option<Oid> {
            if request_rx.is_closed() && request_rx.is_empty() {
                future::pending().await
            } else {
                request_rx.recv().await.ok()
            }
        }

        let reader = match backend.commit_data_reader() {
            Ok(reader) => reader,
            Err(error) => {
                log::error!("failed to create commit data reader: {error:?}");
                return;
            }
        };

        let read_commit_data = |sha| reader.read(sha).map(move |result| (sha, result));
        let mut read_futures = FuturesUnordered::new();

        loop {
            if read_futures.is_empty() {
                let timeout = background_executor.timer(Duration::from_secs(10));

                futures::select_biased! {
                    sha = futures::FutureExt::fuse(receive_commit_data_request(&request_rx)) => {
                        if let Some(sha) = sha {
                            read_futures.push(read_commit_data(sha));
                        }
                    }
                    _ = futures::FutureExt::fuse(timeout) => {
                        break;
                    }
                }
            }

            let next_read = read_futures.next().fuse();
            futures::pin_mut!(next_read);

            futures::select_biased! {
                result = next_read => {
                    let Some((sha, result)) = result else {
                        continue;
                    };

                    match result {
                        Ok(commit_data) => {
                            if result_tx.send((sha, commit_data)).await.is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            log::error!("failed to read commit data for {sha}: {error:?}");
                        }
                    }
                }
                sha = futures::FutureExt::fuse(receive_commit_data_request(&request_rx)) => {
                    if let Some(sha) = sha {
                        read_futures.push(read_commit_data(sha));
                    }
                }
            }
        }

        drop(result_tx);
    }

    async fn remote_commit_data_reader(
        project_id: ProjectId,
        client: AnyProtoClient,
        repository_id: RepositoryId,
        request_rx: smol::channel::Receiver<Oid>,
        result_tx: smol::channel::Sender<(Oid, CommitData)>,
        background_executor: BackgroundExecutor,
    ) {
        let mut response_futures =
            FuturesUnordered::<BoxFuture<'static, Result<proto::GetCommitDataResponse>>>::new();
        let mut accept_requests = true;
        let mut next_request = Self::get_next_request(
            project_id,
            client.clone(),
            repository_id,
            &request_rx,
            &background_executor,
        )
        .boxed()
        .fuse();

        loop {
            if !accept_requests && response_futures.is_empty() {
                break;
            }

            if response_futures.is_empty() {
                match (&mut next_request).await {
                    NextCommitDataRequest::Request(request) => {
                        response_futures.push(request);
                        next_request = Self::get_next_request(
                            project_id,
                            client.clone(),
                            repository_id,
                            &request_rx,
                            &background_executor,
                        )
                        .boxed()
                        .fuse();
                    }
                    NextCommitDataRequest::Closed | NextCommitDataRequest::Idle => break,
                }
            }

            let next_response = response_futures.next().fuse();
            futures::pin_mut!(next_response);

            futures::select_biased! {
                request = next_request => {
                    match request {
                        NextCommitDataRequest::Request(request) => {
                            response_futures.push(request);
                        }
                        NextCommitDataRequest::Idle => {}
                        NextCommitDataRequest::Closed => {
                            accept_requests = false;
                        }
                    }

                    if accept_requests {
                        next_request = Self::get_next_request(
                            project_id,
                            client.clone(),
                            repository_id,
                            &request_rx,
                            &background_executor,
                        )
                        .boxed()
                        .fuse();
                    }
                }
                result = next_response => {
                    let Some(result) = result else {
                        continue;
                    };

                    if let Ok(commit_data) = result {
                        for commit in commit_data.commits {
                            let Ok(commit_data) = commit_data_from_proto(commit) else {
                                continue;
                            };

                            if result_tx
                                .send((commit_data.sha, commit_data))
                                .await
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                }
            }
        }

        drop(result_tx);
    }

    async fn get_next_request(
        project_id: ProjectId,
        client: AnyProtoClient,
        repository_id: RepositoryId,
        request_rx: &smol::channel::Receiver<Oid>,
        background_executor: &BackgroundExecutor,
    ) -> NextCommitDataRequest {
        let mut queued_shas = Vec::with_capacity(64);

        loop {
            if queued_shas.len() >= 64 {
                break;
            }

            let timeout = background_executor.timer(Duration::from_millis(5));

            futures::select_biased! {
                sha = futures::FutureExt::fuse(request_rx.recv()) => {
                    let Ok(sha) = sha else {
                        break;
                    };

                    queued_shas.push(sha);

                }
                _ = futures::FutureExt::fuse(timeout) => {
                    break;
                }
            }
        }

        if queued_shas.is_empty() && request_rx.is_closed() {
            NextCommitDataRequest::Closed
        } else if queued_shas.is_empty() {
            NextCommitDataRequest::Idle
        } else {
            NextCommitDataRequest::Request(
                client
                    .request(proto::GetCommitData {
                        project_id: project_id.to_proto(),
                        repository_id: repository_id.to_proto(),
                        shas: queued_shas.into_iter().map(|oid| oid.to_string()).collect(),
                    })
                    .boxed(),
            )
        }
    }

    fn buffer_store(&self, cx: &App) -> Option<Entity<BufferStore>> {
        Some(self.git_store.upgrade()?.read(cx).buffer_store.clone())
    }

    fn save_buffers<'a>(
        &self,
        entries: impl IntoIterator<Item = &'a RepoPath>,
        cx: &mut Context<Self>,
    ) -> Vec<Task<anyhow::Result<()>>> {
        let mut save_futures = Vec::new();
        if let Some(buffer_store) = self.buffer_store(cx) {
            buffer_store.update(cx, |buffer_store, cx| {
                for path in entries {
                    let Some(project_path) = self.repo_path_to_project_path(path, cx) else {
                        continue;
                    };
                    if let Some(buffer) = buffer_store.get_by_path(&project_path)
                        && buffer
                            .read(cx)
                            .file()
                            .is_some_and(|file| file.disk_state().exists())
                        && buffer.read(cx).has_unsaved_edits()
                    {
                        save_futures.push(buffer_store.save_buffer(buffer, cx));
                    }
                }
            })
        }
        save_futures
    }

    pub fn stage_entries(
        &mut self,
        entries: Vec<RepoPath>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        self.stage_or_unstage_entries(true, entries, cx)
    }

    pub fn unstage_entries(
        &mut self,
        entries: Vec<RepoPath>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        self.stage_or_unstage_entries(false, entries, cx)
    }

    fn stage_or_unstage_entries(
        &mut self,
        stage: bool,
        entries: Vec<RepoPath>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        if entries.is_empty() {
            return Task::ready(Ok(()));
        }
        let Some(git_store) = self.git_store.upgrade() else {
            return Task::ready(Ok(()));
        };
        let id = self.id;
        let save_tasks = self.save_buffers(&entries, cx);
        let paths = entries
            .iter()
            .map(|p| p.as_unix_str())
            .collect::<Vec<_>>()
            .join(" ");
        let status = if stage {
            format!("git add {paths}")
        } else {
            format!("git reset {paths}")
        };
        let job_key = GitJobKey::WriteIndex(entries.clone());

        self.spawn_job_with_tracking(
            entries.clone(),
            if stage {
                pending_op::GitStatus::Staged
            } else {
                pending_op::GitStatus::Unstaged
            },
            cx,
            async move |this, cx| {
                for save_task in save_tasks {
                    save_task.await?;
                }

                this.update(cx, |this, cx| {
                    let weak_this = cx.weak_entity();
                    this.send_keyed_job(
                        "stage_or_unstage_entries",
                        Some(job_key),
                        Some(status.into()),
                        move |git_repo, mut cx| async move {
                            let hunk_staging_operation_counts = weak_this
                                .update(&mut cx, |this, cx| {
                                    let mut hunk_staging_operation_counts = HashMap::default();
                                    for path in &entries {
                                        let Some(project_path) =
                                            this.repo_path_to_project_path(path, cx)
                                        else {
                                            continue;
                                        };
                                        let Some(buffer) = git_store
                                            .read(cx)
                                            .buffer_store
                                            .read(cx)
                                            .get_by_path(&project_path)
                                        else {
                                            continue;
                                        };
                                        let Some(diff_state) = git_store
                                            .read(cx)
                                            .diffs
                                            .get(&buffer.read(cx).remote_id())
                                            .cloned()
                                        else {
                                            continue;
                                        };
                                        let buffer_snapshot = buffer.read(cx).text_snapshot();
                                        let hunk_staging_operation_count =
                                            diff_state.update(cx, |diff_state, cx| {
                                                diff_state
                                                    .mark_whole_file_stage_or_unstage_pending(
                                                        stage,
                                                        &buffer_snapshot,
                                                        cx,
                                                    );
                                                diff_state.hunk_staging_operation_count += 1;
                                                diff_state.hunk_staging_operation_count
                                            });
                                        hunk_staging_operation_counts.insert(
                                            diff_state.downgrade(),
                                            hunk_staging_operation_count,
                                        );
                                    }
                                    hunk_staging_operation_counts
                                })
                                .unwrap_or_default();

                            let result = match git_repo {
                                RepositoryState::Local(LocalRepositoryState {
                                    backend,
                                    environment,
                                    ..
                                }) => {
                                    if stage {
                                        backend.stage_paths(entries, environment.clone()).await
                                    } else {
                                        backend.unstage_paths(entries, environment.clone()).await
                                    }
                                }
                                RepositoryState::Remote(RemoteRepositoryState {
                                    project_id,
                                    client,
                                }) => {
                                    if stage {
                                        client
                                            .request(proto::Stage {
                                                project_id: project_id.0,
                                                repository_id: id.to_proto(),
                                                paths: entries
                                                    .into_iter()
                                                    .map(|repo_path| {
                                                        repo_path.as_unix_str().to_owned()
                                                    })
                                                    .collect(),
                                            })
                                            .await
                                            .context("sending stage request")
                                            .map(|_| ())
                                    } else {
                                        client
                                            .request(proto::Unstage {
                                                project_id: project_id.0,
                                                repository_id: id.to_proto(),
                                                paths: entries
                                                    .into_iter()
                                                    .map(|repo_path| {
                                                        repo_path.as_unix_str().to_owned()
                                                    })
                                                    .collect(),
                                            })
                                            .await
                                            .context("sending unstage request")
                                            .map(|_| ())
                                    }
                                }
                            };

                            for (diff_state, hunk_staging_operation_count) in
                                hunk_staging_operation_counts
                            {
                                diff_state
                                    .update(&mut cx, |diff_state, cx| {
                                        if result.is_ok() {
                                            diff_state.hunk_staging_operation_count_as_of_write =
                                                hunk_staging_operation_count;
                                        } else {
                                            diff_state.clear_pending_hunks(cx);
                                        }
                                    })
                                    .ok();
                            }

                            result
                        },
                    )
                })?
                .await?
            },
        )
    }

    pub fn stage_all(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        let snapshot = self.snapshot.clone();
        let pending_ops = self.pending_ops.clone();
        let to_stage = cx.background_spawn(async move {
            snapshot
                .status()
                .filter_map(|entry| {
                    if let Some(ops) = pending_ops
                        .get(&PathKey(entry.repo_path.as_ref().clone()), ())
                        .filter(|ops| !ops.last_op_errored())
                    {
                        if ops.staging() || ops.staged() {
                            None
                        } else {
                            Some(entry.repo_path)
                        }
                    } else if entry.status.staging().is_fully_staged() {
                        None
                    } else {
                        Some(entry.repo_path)
                    }
                })
                .collect()
        });

        cx.spawn(async move |this, cx| {
            let to_stage = to_stage.await;
            this.update(cx, |this, cx| {
                this.stage_or_unstage_entries(true, to_stage, cx)
            })?
            .await
        })
    }

    pub fn unstage_all(&mut self, cx: &mut Context<Self>) -> Task<anyhow::Result<()>> {
        let snapshot = self.snapshot.clone();
        let pending_ops = self.pending_ops.clone();
        let to_unstage = cx.background_spawn(async move {
            snapshot
                .status()
                .filter_map(|entry| {
                    if let Some(ops) = pending_ops
                        .get(&PathKey(entry.repo_path.as_ref().clone()), ())
                        .filter(|ops| !ops.last_op_errored())
                    {
                        if !ops.staging() && !ops.staged() {
                            None
                        } else {
                            Some(entry.repo_path)
                        }
                    } else if entry.status.staging().is_fully_unstaged() {
                        None
                    } else {
                        Some(entry.repo_path)
                    }
                })
                .collect()
        });

        cx.spawn(async move |this, cx| {
            let to_unstage = to_unstage.await;
            this.update(cx, |this, cx| {
                this.stage_or_unstage_entries(false, to_unstage, cx)
            })?
            .await
        })
    }

    pub fn stash_all(
        &mut self,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let to_stash = self.cached_status().map(|entry| entry.repo_path).collect();

        self.stash_entries(to_stash, message, cx)
    }

    pub fn stash_tracked(
        &mut self,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        // `is_created` rather than `is_untracked`, so that staging a new file does not
        // move it out of the untracked set: `git add` makes it `Tracked { Added }`, but
        // the panel still lists it under "Untracked" and the user expects it left alone.
        let to_stash: Vec<_> = self
            .cached_status()
            .filter(|entry| !entry.status.is_created())
            .map(|entry| entry.repo_path)
            .collect();

        // An empty pathspec would make `git stash push` stash everything.
        if to_stash.is_empty() {
            return Task::ready(Ok(()));
        }
        self.stash_entries(to_stash, message, cx)
    }

    pub fn stash_entries(
        &mut self,
        entries: Vec<RepoPath>,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let id = self.id;

        cx.spawn(async move |this, cx| {
            this.update(cx, |this, _| {
                this.send_job("stash_entries", None, move |git_repo, _cx| async move {
                    match git_repo {
                        RepositoryState::Local(LocalRepositoryState {
                            backend,
                            environment,
                            ..
                        }) => backend.stash_paths(entries, message, environment).await,
                        RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                            client
                                .request(proto::Stash {
                                    project_id: project_id.0,
                                    repository_id: id.to_proto(),
                                    paths: entries
                                        .into_iter()
                                        .map(|repo_path| repo_path.as_unix_str().to_owned())
                                        .collect(),
                                    message,
                                    staged: None,
                                })
                                .await?;
                            Ok(())
                        }
                    }
                })
            })?
            .await??;
            Ok(())
        })
    }

    pub fn stash_staged(
        &mut self,
        message: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let id = self.id;

        cx.spawn(async move |this, cx| {
            this.update(cx, |this, _| {
                this.send_job("stash_staged", None, move |git_repo, _cx| async move {
                    match git_repo {
                        RepositoryState::Local(LocalRepositoryState {
                            backend,
                            environment,
                            ..
                        }) => backend.stash_staged(message, environment).await,
                        RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                            client
                                .request(proto::Stash {
                                    project_id: project_id.0,
                                    repository_id: id.to_proto(),
                                    paths: Vec::new(),
                                    message,
                                    staged: Some(true),
                                })
                                .await?;
                            Ok(())
                        }
                    }
                })
            })?
            .await??;
            Ok(())
        })
    }

    pub fn stash_pop(
        &mut self,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let id = self.id;
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, _| {
                this.send_job("stash_pop", None, move |git_repo, _cx| async move {
                    match git_repo {
                        RepositoryState::Local(LocalRepositoryState {
                            backend,
                            environment,
                            ..
                        }) => backend.stash_pop(index, environment).await,
                        RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                            client
                                .request(proto::StashPop {
                                    project_id: project_id.0,
                                    repository_id: id.to_proto(),
                                    stash_index: index.map(|i| i as u64),
                                })
                                .await
                                .context("sending stash pop request")?;
                            Ok(())
                        }
                    }
                })
            })?
            .await??;
            Ok(())
        })
    }

    pub fn stash_apply(
        &mut self,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> Task<anyhow::Result<()>> {
        let id = self.id;
        cx.spawn(async move |this, cx| {
            this.update(cx, |this, _| {
                this.send_job("stash_apply", None, move |git_repo, _cx| async move {
                    match git_repo {
                        RepositoryState::Local(LocalRepositoryState {
                            backend,
                            environment,
                            ..
                        }) => backend.stash_apply(index, environment).await,
                        RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                            client
                                .request(proto::StashApply {
                                    project_id: project_id.0,
                                    repository_id: id.to_proto(),
                                    stash_index: index.map(|i| i as u64),
                                })
                                .await
                                .context("sending stash apply request")?;
                            Ok(())
                        }
                    }
                })
            })?
            .await??;
            Ok(())
        })
    }

    pub fn add_path_to_gitignore(
        &mut self,
        repo_path: &RepoPath,
        is_dir: bool,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let work_dir = self.snapshot.work_directory_abs_path.clone();
        let path_display = repo_path.as_ref().display(PathStyle::Unix);
        let path = repo_path.as_unix_str().to_owned();
        let file_path_str = if is_dir {
            format!("{}/", path_display)
        } else {
            path_display.to_string()
        };

        self.send_job(
            "add_path_to_gitignore",
            None,
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState { fs, .. }) => {
                        append_pattern_to_ignore_file(
                            fs,
                            work_dir.join(".gitignore"),
                            file_path_str,
                        )
                        .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitAddPathToGitignore {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                path,
                                is_dir,
                            })
                            .await
                            .context("sending add path to .gitignore request")?;
                        Ok(())
                    }
                }
            },
        )
    }

    pub fn add_path_to_git_info_exclude(
        &mut self,
        repo_path: &RepoPath,
        is_dir: bool,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let repository_dir = self.snapshot.common_dir_abs_path.clone();
        let path_display = repo_path.as_ref().display(PathStyle::Unix);
        let path = repo_path.as_unix_str().to_owned();
        let file_path_str = if is_dir {
            format!("{}/", path_display)
        } else {
            path_display.to_string()
        };

        self.send_job(
            "add_path_to_git_info_exclude",
            None,
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState { fs, .. }) => {
                        append_pattern_to_ignore_file(
                            fs,
                            repository_dir.join(git::REPO_EXCLUDE),
                            file_path_str,
                        )
                        .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitAddPathToGitInfoExclude {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                path,
                                is_dir,
                            })
                            .await
                            .context("sending add path to .git/info/exclude request")?;
                        Ok(())
                    }
                }
            },
        )
    }

    pub fn stash_drop(
        &mut self,
        index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let id = self.id;
        let updates_tx = self
            .git_store()
            .and_then(|git_store| match &git_store.read(cx).state {
                GitStoreState::Local { downstream, .. } => downstream
                    .as_ref()
                    .map(|downstream| downstream.updates_tx.clone()),
                _ => None,
            });
        let this = cx.weak_entity();
        self.send_job("stash_drop", None, move |git_repo, mut cx| async move {
            match git_repo {
                RepositoryState::Local(LocalRepositoryState {
                    backend,
                    environment,
                    ..
                }) => {
                    // TODO would be nice to not have to do this manually
                    let result = backend.stash_drop(index, environment).await;
                    if result.is_ok()
                        && let Ok(stash_entries) = backend.stash_entries().await
                    {
                        let snapshot = this.update(&mut cx, |this, cx| {
                            this.snapshot.stash_entries = stash_entries;
                            cx.emit(RepositoryEvent::StashEntriesChanged);
                            this.snapshot.clone()
                        })?;
                        if let Some(updates_tx) = updates_tx {
                            updates_tx
                                .unbounded_send(DownstreamUpdate::UpdateRepository(snapshot))
                                .ok();
                        }
                    }

                    result
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    client
                        .request(proto::StashDrop {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            stash_index: index.map(|i| i as u64),
                        })
                        .await
                        .context("sending stash pop request")?;
                    Ok(())
                }
            }
        })
    }

    // Kept for wire compatibility: older remote clients run the pre-commit hook explicitly
    // via `proto::RunGitHook` before committing. New code lets `git commit` run hooks itself.
    //
    // TODO: remove together with `proto::RunGitHook` once all supported peers commit without
    // sending it (see the deprecation note on the message in git.proto).
    pub fn run_hook(&mut self, hook: RunHook, _cx: &mut App) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "run_hook",
            Some(format!("git hook {}", hook.as_str()).into()),
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState {
                        backend,
                        environment,
                        ..
                    }) => backend.run_hook(hook, environment.clone()).await,
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::RunGitHook {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                hook: hook.to_proto(),
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn commit(
        &mut self,
        message: SharedString,
        name_and_email: Option<(SharedString, SharedString)>,
        options: CommitOptions,
        askpass: AskPassDelegate,
        _cx: &mut App,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let askpass_delegates = self.askpass_delegates.clone();
        let askpass_id = util::post_inc(&mut self.latest_askpass_id);

        self.send_job(
            "commit",
            Some("git commit".into()),
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState {
                        backend,
                        environment,
                        ..
                    }) => {
                        backend
                            .commit(message, name_and_email, options, askpass, environment)
                            .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let _askpass_operation =
                            RemoteAskPassOperation::new(askpass_id, askpass, askpass_delegates);
                        let (name, email) = name_and_email.unzip();
                        client
                            .request(proto::Commit {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                message: String::from(message),
                                name: name.map(String::from),
                                email: email.map(String::from),
                                options: Some(proto::commit::CommitOptions {
                                    amend: options.amend,
                                    signoff: options.signoff,
                                    allow_empty: options.allow_empty,
                                    no_verify: options.no_verify,
                                }),
                                askpass_id,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    async fn refresh_branch_list(
        this: &WeakEntity<Self>,
        backend: Arc<dyn GitRepository>,
        updates_tx: Option<mpsc::UnboundedSender<DownstreamUpdate>>,
        cx: &mut AsyncApp,
    ) -> Result<()> {
        let branches_scan = backend.branches().await?;
        let branch_list_error = branches_scan.error;
        let remote_default_branch = branches_scan.remote_default_branch;
        let branch_list: Arc<[Branch]> = branches_scan.branches.into();
        let branch = branch_list.iter().find(|branch| branch.is_head).cloned();
        log::info!("head branch after scan is {branch:?}");
        let snapshot = this.update(cx, |this, cx| {
            let head_changed = branch != this.snapshot.branch;
            let branch_list_changed = *branch_list != *this.snapshot.branch_list;
            let branch_list_error_changed = this.snapshot.branch_list_error != branch_list_error;
            this.snapshot.branch = branch;
            this.snapshot.branch_list = branch_list;
            this.snapshot.branch_list_error = branch_list_error;
            this.snapshot.remote_default_branch = remote_default_branch;
            if head_changed {
                cx.emit(RepositoryEvent::HeadChanged);
            }
            if branch_list_changed || branch_list_error_changed {
                cx.emit(RepositoryEvent::BranchListChanged);
            }
            this.snapshot.clone()
        })?;
        if let Some(updates_tx) = updates_tx {
            updates_tx
                .unbounded_send(DownstreamUpdate::UpdateRepository(snapshot))
                .ok();
        }
        Ok(())
    }

    fn restart_auto_fetch_timer(&mut self, cx: &mut Context<Self>) {
        let git_settings = &ProjectSettings::get_global(cx).git;
        let enabled = git_settings.auto_fetch.enabled;
        let interval_secs = git_settings.auto_fetch.interval_secs;

        if self.auto_fetch.enabled == enabled && self.auto_fetch.interval_secs == interval_secs {
            return;
        }

        self.auto_fetch.enabled = enabled;
        self.auto_fetch.interval_secs = interval_secs;

        if !enabled {
            self.auto_fetch.task = None;
            return;
        }

        let interval = Duration::from_secs(interval_secs);

        self.auto_fetch.task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(interval).await;
                // Re-checked every tick rather than once up front, because a
                // repository can be trusted (or restricted) at any point in the
                // session.
                let fetch = this.update(cx, |this, cx| {
                    this.is_trusted().then(|| this.auto_fetch(cx))
                });
                match fetch {
                    Ok(Some(fetch)) => {
                        if let Err(error) = fetch.await {
                            log::debug!("auto-fetch failed: {error:#}");
                        }
                    }
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        }));
    }

    fn auto_fetch(&mut self, cx: &mut Context<Self>) -> Task<Result<()>> {
        let default_branch = self.default_branch(true);
        let remotes = self.get_remotes(None, false);
        cx.spawn(async move |this, cx| {
            let default_branch = default_branch.await??;
            let remotes = remotes.await??;
            let (default_remote, branch_remote) = this.read_with(cx, |this, _| {
                let default_remote = default_branch
                    .and_then(|name| {
                        this.branch_list
                            .iter()
                            .find(|branch| branch.is_remote() && branch.name() == name.as_ref())
                            .or_else(|| {
                                this.branch_list.iter().find(|branch| {
                                    !branch.is_remote() && branch.name() == name.as_ref()
                                })
                            })
                    })
                    .and_then(|branch| {
                        branch.remote_name().or_else(|| {
                            branch
                                .upstream
                                .as_ref()
                                .and_then(|upstream| upstream.remote_name())
                        })
                    })
                    .map(str::to_owned);
                let branch_remote = this
                    .branch
                    .as_ref()
                    .and_then(|branch| branch.upstream.as_ref())
                    .and_then(|upstream| upstream.remote_name())
                    .map(str::to_owned);
                (default_remote, branch_remote)
            })?;
            for remote in remotes {
                if Some(remote.name.as_ref()) != default_remote.as_deref()
                    && Some(remote.name.as_ref()) != branch_remote.as_deref()
                {
                    continue;
                }
                let fetch = this.update(cx, |this, cx| {
                    this.fetch(FetchOptions::Remote(remote), None, cx)
                })?;
                if let Err(error) = fetch.await? {
                    log::debug!("auto-fetch failed: {error:#}");
                }
            }
            Ok(())
        })
    }

    pub fn unshallow_state(&self) -> UnshallowState {
        self.unshallow_state
    }

    pub fn fetch_unshallow(
        &mut self,
        askpass: AskPassDelegate,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<RemoteCommandOutput>> {
        let receiver = self.fetch(FetchOptions::Unshallow, Some(askpass), cx);
        self.unshallow_state = UnshallowState::InProgress;
        cx.notify();
        let (tx, rx) = oneshot::channel();
        cx.spawn(async move |this, cx| {
            let result = receiver.await;
            let succeeded = matches!(&result, Ok(Ok(_)));
            this.update(cx, |this, cx| {
                this.unshallow_state = if succeeded {
                    UnshallowState::Unshallowed
                } else {
                    UnshallowState::Idle
                };
                cx.notify();
            })
            .ok();
            if let Ok(result) = result {
                tx.send(result).ok();
            }
        })
        .detach();
        rx
    }

    pub fn fetch(
        &mut self,
        fetch_options: FetchOptions,
        askpass: Option<AskPassDelegate>,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<RemoteCommandOutput>> {
        let askpass_delegates = self.askpass_delegates.clone();
        let askpass_id = util::post_inc(&mut self.latest_askpass_id);
        let id = self.id;

        let updates_tx = self
            .git_store()
            .and_then(|git_store| match &git_store.read(cx).state {
                GitStoreState::Local { downstream, .. } => downstream
                    .as_ref()
                    .map(|downstream| downstream.updates_tx.clone()),
                _ => None,
            });

        let this = cx.weak_entity();
        let status = askpass.is_some().then(|| "git fetch".into());
        self.send_job("fetch", status, move |git_repo, mut cx| async move {
            match git_repo {
                RepositoryState::Local(LocalRepositoryState {
                    backend,
                    environment,
                    ..
                }) => {
                    if askpass.is_none() && !backend.is_trusted() {
                        bail!("auto-fetch requires a trusted repository");
                    }
                    let result = backend
                        .fetch(fetch_options, askpass, environment, cx.clone())
                        .await;
                    if result.is_ok() {
                        Self::refresh_branch_list(&this, backend, updates_tx, &mut cx).await?;
                    }
                    result
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let Some(askpass) = askpass else {
                        bail!("auto-fetch must run on the repository host");
                    };
                    let _askpass_operation =
                        RemoteAskPassOperation::new(askpass_id, askpass, askpass_delegates);

                    let response = client
                        .request(proto::Fetch {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            askpass_id,
                            remote: fetch_options.to_proto(),
                            unshallow: fetch_options == FetchOptions::Unshallow,
                        })
                        .await?;

                    Ok(RemoteCommandOutput {
                        stdout: response.stdout,
                        stderr: response.stderr,
                    })
                }
            }
        })
    }

    pub fn push(
        &mut self,
        branch: SharedString,
        remote_branch: SharedString,
        remote: SharedString,
        options: Option<PushOptions>,
        askpass: AskPassDelegate,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<Result<RemoteCommandOutput>> {
        let askpass_delegates = self.askpass_delegates.clone();
        let askpass_id = util::post_inc(&mut self.latest_askpass_id);
        let id = self.id;

        let args = options
            .map(|option| match option {
                PushOptions::SetUpstream => " --set-upstream",
                PushOptions::Force => " --force-with-lease",
            })
            .unwrap_or("");

        let updates_tx = self
            .git_store()
            .and_then(|git_store| match &git_store.read(cx).state {
                GitStoreState::Local { downstream, .. } => downstream
                    .as_ref()
                    .map(|downstream| downstream.updates_tx.clone()),
                _ => None,
            });

        let this = cx.weak_entity();
        self.send_job(
            "push",
            Some(format!("git push {} {} {}:{}", args, remote, branch, remote_branch).into()),
            move |git_repo, mut cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState {
                        backend,
                        environment,
                        ..
                    }) => {
                        let result = backend
                            .push(
                                branch.to_string(),
                                remote_branch.to_string(),
                                remote.to_string(),
                                options,
                                askpass,
                                environment.clone(),
                                cx.clone(),
                            )
                            .await;
                        // TODO would be nice to not have to do this manually
                        if result.is_ok() {
                            Self::refresh_branch_list(&this, backend, updates_tx, &mut cx).await?;
                        }
                        result
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let _askpass_operation =
                            RemoteAskPassOperation::new(askpass_id, askpass, askpass_delegates);
                        let response = client
                            .request(proto::Push {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                askpass_id,
                                branch_name: branch.to_string(),
                                remote_branch_name: remote_branch.to_string(),
                                remote_name: remote.to_string(),
                                options: options.map(|options| match options {
                                    PushOptions::Force => proto::push::PushOptions::Force,
                                    PushOptions::SetUpstream => {
                                        proto::push::PushOptions::SetUpstream
                                    }
                                }
                                    as i32),
                            })
                            .await?;

                        Ok(RemoteCommandOutput {
                            stdout: response.stdout,
                            stderr: response.stderr,
                        })
                    }
                }
            },
        )
    }

    pub fn pull(
        &mut self,
        branch: Option<SharedString>,
        remote: SharedString,
        rebase: bool,
        askpass: AskPassDelegate,
        _cx: &mut App,
    ) -> oneshot::Receiver<Result<RemoteCommandOutput>> {
        let askpass_delegates = self.askpass_delegates.clone();
        let askpass_id = util::post_inc(&mut self.latest_askpass_id);
        let id = self.id;

        let mut status = "git pull".to_string();
        if rebase {
            status.push_str(" --rebase");
        }
        status.push_str(&format!(" {}", remote));
        if let Some(b) = &branch {
            status.push_str(&format!(" {}", b));
        }

        self.send_job(
            "pull",
            Some(status.into()),
            move |git_repo, cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState {
                        backend,
                        environment,
                        ..
                    }) => {
                        backend
                            .pull(
                                branch.as_ref().map(|b| b.to_string()),
                                remote.to_string(),
                                rebase,
                                askpass,
                                environment.clone(),
                                cx,
                            )
                            .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let _askpass_operation =
                            RemoteAskPassOperation::new(askpass_id, askpass, askpass_delegates);
                        let response = client
                            .request(proto::Pull {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                askpass_id,
                                rebase,
                                branch_name: branch.as_ref().map(|b| b.to_string()),
                                remote_name: remote.to_string(),
                            })
                            .await?;

                        Ok(RemoteCommandOutput {
                            stdout: response.stdout,
                            stderr: response.stderr,
                        })
                    }
                }
            },
        )
    }

    fn spawn_set_index_text_job(
        &mut self,
        path: RepoPath,
        content: Option<String>,
        encoding: &'static encoding_rs::Encoding,
        has_bom: bool,
        hunk_staging_operation_count: Option<usize>,
        cx: &mut Context<Self>,
    ) -> oneshot::Receiver<anyhow::Result<()>> {
        let id = self.id;
        let this = cx.weak_entity();
        let git_store = self.git_store.clone();
        let abs_path = self.snapshot.repo_path_to_abs_path(&path);
        self.send_keyed_job(
            "spawn_set_index_text_job",
            Some(GitJobKey::WriteIndex(vec![path.clone()])),
            None,
            move |git_repo, mut cx| async move {
                log::debug!(
                    "start updating index text for buffer {}",
                    path.as_unix_str()
                );

                match git_repo {
                    RepositoryState::Local(LocalRepositoryState {
                        fs,
                        backend,
                        environment,
                        ..
                    }) => {
                        let executable = match fs.metadata(&abs_path).await {
                            Ok(Some(meta)) => meta.is_executable,
                            Ok(None) => false,
                            Err(_err) => false,
                        };
                        let content =
                            content.map(|content| encode_text(content, encoding, has_bom));
                        backend
                            .set_index_text(path.clone(), content, environment.clone(), executable)
                            .await?;
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::SetIndexText {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                path: path.as_unix_str().to_owned(),
                                text: content,
                            })
                            .await?;
                    }
                }
                log::debug!(
                    "finish updating index text for buffer {}",
                    path.as_unix_str()
                );

                if let Some(hunk_staging_operation_count) = hunk_staging_operation_count {
                    let project_path = this
                        .read_with(&cx, |this, cx| this.repo_path_to_project_path(&path, cx))
                        .ok()
                        .flatten();
                    git_store
                        .update(&mut cx, |git_store, cx| {
                            let buffer_id = git_store
                                .buffer_store
                                .read(cx)
                                .get_by_path(&project_path?)?
                                .read(cx)
                                .remote_id();
                            let diff_state = git_store.diffs.get(&buffer_id)?;
                            diff_state.update(cx, |diff_state, _| {
                                diff_state.hunk_staging_operation_count_as_of_write =
                                    hunk_staging_operation_count;
                            });
                            Some(())
                        })
                        .context("Git store dropped")?;
                }
                Ok(())
            },
        )
    }

    pub fn create_remote(
        &mut self,
        remote_name: String,
        remote_url: String,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "create_remote",
            Some(format!("git remote add {remote_name} {remote_url}").into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.create_remote(remote_name, remote_url).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitCreateRemote {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                remote_name,
                                remote_url,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn remove_remote(&mut self, remote_name: String) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "remove_remote",
            Some(format!("git remove remote {remote_name}").into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.remove_remote(remote_name).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitRemoveRemote {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                remote_name,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn get_remotes(
        &mut self,
        branch_name: Option<String>,
        is_push: bool,
    ) -> oneshot::Receiver<Result<Vec<Remote>>> {
        let id = self.id;
        self.send_job("get_remotes", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    let remote = if let Some(branch_name) = branch_name {
                        if is_push {
                            backend.get_push_remote(branch_name).await?
                        } else {
                            backend.get_branch_remote(branch_name).await?
                        }
                    } else {
                        None
                    };

                    match remote {
                        Some(remote) => Ok(vec![remote]),
                        None => backend.get_all_remotes().await,
                    }
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GetRemotes {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            branch_name,
                            is_push,
                        })
                        .await?;

                    let remotes = response
                        .remotes
                        .into_iter()
                        .map(|remotes| Remote {
                            name: remotes.name.into(),
                        })
                        .collect();

                    Ok(remotes)
                }
            }
        })
    }

    pub fn remote_urls(&mut self) -> oneshot::Receiver<Result<HashMap<String, String>>> {
        let id = self.id;
        self.send_job("remote_urls", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    Ok(backend.remote_urls().await)
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GetRemotes {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            branch_name: None,
                            is_push: false,
                        })
                        .await?;

                    Ok(response
                        .remotes
                        .into_iter()
                        .filter_map(|remote| Some((remote.name, remote.url?)))
                        .collect())
                }
            }
        })
    }

    pub fn branches(&mut self) -> oneshot::Receiver<Result<BranchesScanResult>> {
        let id = self.id;
        self.send_job("branches", None, move |repo, _| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.branches().await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GitGetBranches {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                        })
                        .await?;

                    let branches = response
                        .branches
                        .into_iter()
                        .map(|branch| proto_to_branch(&branch))
                        .collect();

                    Ok(BranchesScanResult {
                        branches,
                        error: response.error.map(SharedString::from),
                        remote_default_branch: None,
                    })
                }
            }
        })
    }

    /// If this is a linked worktree (*NOT* the main checkout of a repository),
    /// returns the path for the linked worktree.
    ///
    /// Returns None if this is the main checkout.
    pub fn linked_worktree_path(&self) -> Option<&Arc<Path>> {
        self.snapshot
            .is_linked_worktree()
            .then_some(&self.work_directory_abs_path)
    }

    pub fn git_binary_path(&self, cx: &App) -> Task<Option<PathBuf>> {
        let repository_state = self.repository_state.clone();
        cx.background_spawn(async move {
            match repository_state.await {
                Ok(RepositoryState::Local(LocalRepositoryState { backend, .. })) => {
                    backend.git_binary_path()
                }
                Ok(RepositoryState::Remote(_)) | Err(_) => None,
            }
        })
    }

    pub fn worktrees(&mut self) -> oneshot::Receiver<Result<Vec<GitWorktree>>> {
        let id = self.id;
        self.send_job("worktrees", None, move |repo, _| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.worktrees().await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GitGetWorktrees {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                        })
                        .await?;

                    let worktrees = response
                        .worktrees
                        .into_iter()
                        .map(|worktree| proto_to_worktree(&worktree))
                        .collect();

                    Ok(worktrees)
                }
            }
        })
    }

    pub fn create_worktree(
        &mut self,
        target: CreateWorktreeTarget,
        path: PathBuf,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let job_description = match target.branch_name() {
            Some(branch_name) => format!("git worktree add: {branch_name}"),
            None => "git worktree add (detached)".to_string(),
        };
        self.send_job(
            "create_worktree",
            Some(job_description.into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.create_worktree(target, path).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let (name, commit, use_existing_branch) = match target {
                            CreateWorktreeTarget::ExistingBranch { branch_name } => {
                                (Some(branch_name), None, true)
                            }
                            CreateWorktreeTarget::NewBranch {
                                branch_name,
                                base_sha,
                            } => (Some(branch_name), base_sha, false),
                            CreateWorktreeTarget::Detached { base_sha } => (None, base_sha, false),
                        };

                        client
                            .request(proto::GitCreateWorktree {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                name: name.unwrap_or_default(),
                                directory: path.to_string_lossy().to_string(),
                                commit,
                                use_existing_branch,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    /// Returns the creation time of a linked worktree's git metadata
    /// directory. See [`GitRepository::worktree_created_at`]. For remote
    /// projects the stat runs on the remote host, where the worktree's
    /// filesystem lives.
    pub fn worktree_created_at(
        &mut self,
        worktree_path: PathBuf,
    ) -> oneshot::Receiver<Result<Option<SystemTime>>> {
        let id = self.id;
        self.send_job("worktree_created_at", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.worktree_created_at(worktree_path).await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GitWorktreeCreatedAt {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            worktree_path: worktree_path.to_string_lossy().to_string(),
                        })
                        .await?;
                    Ok(response.created_at.map(SystemTime::from))
                }
            }
        })
    }

    pub fn create_worktree_detached(
        &mut self,
        path: PathBuf,
        commit: String,
    ) -> oneshot::Receiver<Result<()>> {
        self.create_worktree(
            CreateWorktreeTarget::Detached {
                base_sha: Some(commit),
            },
            path,
        )
    }

    pub fn checkout_branch_in_worktree(
        &mut self,
        branch_name: String,
        worktree_path: PathBuf,
        create: bool,
    ) -> oneshot::Receiver<Result<()>> {
        let description = if create {
            format!("git checkout -b {branch_name}")
        } else {
            format!("git checkout {branch_name}")
        };
        self.send_job(
            "checkout_branch_in_worktree",
            Some(description.into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend
                            .checkout_branch_in_worktree(branch_name, worktree_path, create)
                            .await
                    }
                    RepositoryState::Remote(_) => {
                        log::warn!(
                            "checkout_branch_in_worktree not supported for remote repositories"
                        );
                        Ok(())
                    }
                }
            },
        )
    }

    pub fn head_sha(&mut self) -> oneshot::Receiver<Result<Option<String>>> {
        let id = self.id;
        self.send_job("head_sha", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    Ok(backend.head_sha().await)
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GitGetHeadSha {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                        })
                        .await?;

                    Ok(response.sha)
                }
            }
        })
    }

    fn create_ref(&mut self, ref_name: String, commit: String) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let this = self.this.clone();
        self.send_job(
            "create_ref",
            Some(format!("git update-ref {ref_name} {commit}").into()),
            move |repo, mut cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.create_ref(ref_name, commit).await?;
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitEditRef {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                ref_name,
                                action: Some(proto::git_edit_ref::Action::CreateToCommit(commit)),
                            })
                            .await?;
                    }
                }

                this.update(&mut cx, |_, cx| {
                    cx.emit(RepositoryEvent::TagsChanged);
                })?;
                Ok(())
            },
        )
    }

    pub fn create_tag(
        &mut self,
        tag_name: String,
        commit: String,
    ) -> oneshot::Receiver<Result<()>> {
        self.create_ref(format!("refs/tags/{tag_name}"), commit)
    }

    fn edit_ref(
        &mut self,
        ref_name: String,
        commit: Option<String>,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job("edit_ref", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => match commit {
                    Some(commit) => backend.update_ref(ref_name, commit).await,
                    None => backend.delete_ref(ref_name).await,
                },
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let action = match commit {
                        Some(sha) => proto::git_edit_ref::Action::UpdateToCommit(sha),
                        None => {
                            proto::git_edit_ref::Action::Delete(proto::git_edit_ref::DeleteRef {})
                        }
                    };
                    client
                        .request(proto::GitEditRef {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            ref_name,
                            action: Some(action),
                        })
                        .await?;
                    Ok(())
                }
            }
        })
    }

    pub fn update_ref(
        &mut self,
        ref_name: String,
        commit: String,
    ) -> oneshot::Receiver<Result<()>> {
        self.edit_ref(ref_name, Some(commit))
    }

    pub fn delete_ref(&mut self, ref_name: String) -> oneshot::Receiver<Result<()>> {
        self.edit_ref(ref_name, None)
    }

    pub fn repair_worktrees(&mut self) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job("repair_worktrees", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.repair_worktrees().await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    client
                        .request(proto::GitRepairWorktrees {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                        })
                        .await?;
                    Ok(())
                }
            }
        })
    }

    pub fn create_archive_checkpoint(&mut self) -> oneshot::Receiver<Result<(String, String)>> {
        let id = self.id;
        self.send_job(
            "create_archive_checkpoint",
            None,
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.create_archive_checkpoint().await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let response = client
                            .request(proto::GitCreateArchiveCheckpoint {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                            })
                            .await?;
                        Ok((response.staged_commit_sha, response.unstaged_commit_sha))
                    }
                }
            },
        )
    }

    pub fn restore_archive_checkpoint(
        &mut self,
        staged_sha: String,
        unstaged_sha: String,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "restore_archive_checkpoint",
            None,
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend
                            .restore_archive_checkpoint(staged_sha, unstaged_sha)
                            .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitRestoreArchiveCheckpoint {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                staged_commit_sha: staged_sha,
                                unstaged_commit_sha: unstaged_sha,
                            })
                            .await?;
                        Ok(())
                    }
                }
            },
        )
    }

    pub fn remove_worktree(&mut self, path: PathBuf, force: bool) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let repository_anchor_path: Arc<Path> = self.linked_worktree_anchor_path().into();
        self.send_job(
            "remove_worktree",
            Some(format!("git worktree remove: {}", path.display()).into()),
            move |repo, cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, fs, .. }) => {
                        // When forcing, delete the worktree directory ourselves before
                        // invoking git. `git worktree remove` can remove the admin
                        // metadata in `.git/worktrees/<name>` but fail to delete the
                        // working directory (it continues past directory-removal errors),
                        // leaving an orphaned folder on disk. Deleting first guarantees
                        // the directory is gone, and `git worktree remove --force`
                        // tolerates a missing working tree while cleaning up the admin
                        // entry. We keep this inside the `Local` arm so that for remote
                        // projects the deletion runs on the remote machine (where the
                        // `GitRemoveWorktree` RPC is handled against the local repo on
                        // the headless server) using its own filesystem.
                        //
                        // After a successful removal, also delete any empty ancestor
                        // directories between the worktree path and the configured
                        // base directory used when creating linked worktrees.
                        //
                        // Non-force removals are left untouched before git runs:
                        // `git worktree remove` must see the dirty working tree to
                        // refuse the operation.
                        if force {
                            fs.remove_dir(
                                &path,
                                RemoveOptions {
                                    recursive: true,
                                    ignore_if_not_exists: true,
                                },
                            )
                            .await
                            .with_context(|| {
                                format!("failed to delete worktree directory '{}'", path.display())
                            })?;
                        }

                        backend.remove_worktree(path.clone(), force).await?;

                        let managed_worktree_base = cx.update(|cx| {
                            let setting = &ProjectSettings::get_global(cx).git.worktree_directory;
                            worktrees_directory_for_repo(
                                &repository_anchor_path,
                                setting,
                                PathStyle::local(),
                            )
                            .log_err()
                        });

                        if let Some(managed_worktree_base) = managed_worktree_base {
                            remove_empty_managed_worktree_ancestors(
                                fs.as_ref(),
                                &path,
                                &managed_worktree_base,
                            )
                            .await;
                        }

                        Ok(())
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitRemoveWorktree {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                path: path.to_string_lossy().to_string(),
                                force,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn rename_worktree(
        &mut self,
        old_path: PathBuf,
        new_path: PathBuf,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "rename_worktree",
            Some(format!("git worktree move: {}", old_path.display()).into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.rename_worktree(old_path, new_path).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitRenameWorktree {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                old_path: old_path.to_string_lossy().to_string(),
                                new_path: new_path.to_string_lossy().to_string(),
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn default_branch(
        &mut self,
        include_remote_name: bool,
    ) -> oneshot::Receiver<Result<Option<SharedString>>> {
        let id = self.id;
        self.send_job("default_branch", None, move |repo, _| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.default_branch(include_remote_name).await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let response = client
                        .request(proto::GetDefaultBranch {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            include_remote_name,
                        })
                        .await?;

                    anyhow::Ok(response.branch.map(SharedString::from))
                }
            }
        })
    }

    pub fn diff_tree(
        &mut self,
        diff_type: DiffTreeType,
        _cx: &App,
    ) -> oneshot::Receiver<Result<TreeDiff>> {
        let repository_id = self.snapshot.id;
        self.send_job("diff_tree", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.diff_tree(diff_type).await
                }
                RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                    let (is_merge, includes_worktree, base, head) = match diff_type {
                        DiffTreeType::MergeBase { base, head } => (true, false, base, head),
                        // Older servers ignore `includes_worktree` and use the existing fields,
                        // so HEAD keeps this request valid as a committed-only fallback.
                        DiffTreeType::MergeBaseWithWorktree { base } => {
                            (true, true, base, "HEAD".into())
                        }
                        DiffTreeType::Since { base, head } => (false, false, base, head),
                    };
                    let response = client
                        .request(proto::GetTreeDiff {
                            project_id: project_id.0,
                            repository_id: repository_id.0,
                            is_merge,
                            base: base.to_string(),
                            head: head.to_string(),
                            includes_worktree,
                        })
                        .await?;

                    let entries = response
                        .entries
                        .into_iter()
                        .filter_map(|entry| {
                            let status = match entry.status() {
                                proto::tree_diff_status::Status::Added => TreeDiffStatus::Added,
                                proto::tree_diff_status::Status::Modified => {
                                    TreeDiffStatus::Modified {
                                        old: git::Oid::from_str(
                                            &entry.oid.context("missing oid").log_err()?,
                                        )
                                        .log_err()?,
                                    }
                                }
                                proto::tree_diff_status::Status::Deleted => {
                                    TreeDiffStatus::Deleted {
                                        old: git::Oid::from_str(
                                            &entry.oid.context("missing oid").log_err()?,
                                        )
                                        .log_err()?,
                                    }
                                }
                            };
                            Some((
                                RepoPath::from_rel_path(
                                    RelPath::from_unix_str(&entry.path).log_err()?,
                                ),
                                status,
                            ))
                        })
                        .collect();

                    Ok(TreeDiff { entries })
                }
            }
        })
    }

    pub fn diff(&mut self, diff_type: DiffType, _cx: &App) -> oneshot::Receiver<Result<String>> {
        let id = self.id;
        self.send_job("diff", None, move |repo, _cx| async move {
            match repo {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    backend.diff(diff_type).await
                }
                RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                    let (proto_diff_type, merge_base_ref) = match &diff_type {
                        DiffType::HeadToIndex => {
                            (proto::git_diff::DiffType::HeadToIndex.into(), None)
                        }
                        DiffType::HeadToWorktree => {
                            (proto::git_diff::DiffType::HeadToWorktree.into(), None)
                        }
                        DiffType::MergeBase { base_ref } => (
                            proto::git_diff::DiffType::MergeBase.into(),
                            Some(base_ref.to_string()),
                        ),
                    };
                    let response = client
                        .request(proto::GitDiff {
                            project_id: project_id.0,
                            repository_id: id.to_proto(),
                            diff_type: proto_diff_type,
                            merge_base_ref,
                        })
                        .await?;

                    Ok(response.diff)
                }
            }
        })
    }

    pub fn create_branch(
        &mut self,
        branch_name: String,
        base_branch: Option<String>,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let status_msg = if let Some(ref base) = base_branch {
            format!("git switch -c {branch_name} {base}").into()
        } else {
            format!("git switch -c {branch_name}").into()
        };
        self.send_job(
            "create_branch",
            Some(status_msg),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.create_branch(branch_name, base_branch).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitCreateBranch {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                branch_name,
                                base_branch,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn change_branch(&mut self, branch_name: String) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "change_branch",
            Some(format!("git switch {branch_name}").into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.change_branch(branch_name).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitChangeBranch {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                branch_name,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn delete_branch(
        &mut self,
        is_remote: bool,
        branch_name: String,
        force: bool,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        let flag = delete_branch_flag(is_remote, force);
        self.send_job(
            "delete_branch",
            Some(format!("git branch {flag} {branch_name}").into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(state) => {
                        state
                            .backend
                            .delete_branch(is_remote, branch_name, force)
                            .await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitDeleteBranch {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                is_remote,
                                branch_name,
                                force,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn rename_branch(
        &mut self,
        branch: String,
        new_name: String,
    ) -> oneshot::Receiver<Result<()>> {
        let id = self.id;
        self.send_job(
            "rename_branch",
            Some(format!("git branch -m {branch} {new_name}").into()),
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.rename_branch(branch, new_name).await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        client
                            .request(proto::GitRenameBranch {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                                branch,
                                new_name,
                            })
                            .await?;

                        Ok(())
                    }
                }
            },
        )
    }

    pub fn check_for_pushed_commits(&mut self) -> oneshot::Receiver<Result<Vec<SharedString>>> {
        let id = self.id;
        self.send_job(
            "check_for_pushed_commits",
            None,
            move |repo, _cx| async move {
                match repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.check_for_pushed_commit().await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { project_id, client }) => {
                        let response = client
                            .request(proto::CheckForPushedCommits {
                                project_id: project_id.0,
                                repository_id: id.to_proto(),
                            })
                            .await?;

                        let branches = response.pushed_to.into_iter().map(Into::into).collect();

                        Ok(branches)
                    }
                }
            },
        )
    }

    pub(crate) fn apply_remote_update(
        &mut self,
        update: proto::UpdateRepository,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        if let Some(repository_dir_abs_path) = &update.repository_dir_abs_path {
            self.snapshot.repository_dir_abs_path =
                Path::new(repository_dir_abs_path.as_str()).into();
        }
        if let Some(common_dir_abs_path) = &update.common_dir_abs_path {
            self.snapshot.common_dir_abs_path = Path::new(common_dir_abs_path.as_str()).into();
        }

        let new_branch = update.branch_summary.as_ref().map(proto_to_branch);
        let new_head_commit = update
            .head_commit_details
            .as_ref()
            .map(proto_to_commit_details);
        if self.snapshot.branch != new_branch || self.snapshot.head_commit != new_head_commit {
            cx.emit(RepositoryEvent::HeadChanged)
        }
        self.snapshot.branch = new_branch;
        self.snapshot.head_commit = new_head_commit;

        if update.is_last_update {
            let new_branch_list: Arc<[Branch]> =
                update.branch_list.iter().map(proto_to_branch).collect();
            let new_branch_list_error = update.branch_list_error.map(SharedString::from);
            if *self.snapshot.branch_list != *new_branch_list
                || self.snapshot.branch_list_error != new_branch_list_error
            {
                cx.emit(RepositoryEvent::BranchListChanged);
            }
            self.snapshot.branch_list = new_branch_list;
            self.snapshot.branch_list_error = new_branch_list_error;
        }

        // We don't store any merge head state for downstream projects; the upstream
        // will track it and we will just get the updated conflicts
        let new_merge_heads = TreeMap::from_ordered_entries(
            update
                .current_merge_conflicts
                .into_iter()
                .filter_map(|path| Some((RepoPath::from_proto(&path).ok()?, vec![]))),
        );
        let conflicts_changed =
            self.snapshot.merge.merge_heads_by_conflicted_path != new_merge_heads;
        self.snapshot.merge.merge_heads_by_conflicted_path = new_merge_heads;
        self.snapshot.merge.message = update.merge_message.map(SharedString::from);
        let new_stash_entries = GitStash {
            entries: update
                .stash_entries
                .iter()
                .filter_map(|entry| proto_to_stash(entry).ok())
                .collect(),
        };
        if self.snapshot.stash_entries != new_stash_entries {
            cx.emit(RepositoryEvent::StashEntriesChanged)
        }
        self.snapshot.stash_entries = new_stash_entries;
        let new_linked_worktrees: Arc<[GitWorktree]> = update
            .linked_worktrees
            .iter()
            .map(proto_to_worktree)
            .collect();
        if *self.snapshot.linked_worktrees != *new_linked_worktrees {
            cx.emit(RepositoryEvent::GitWorktreeListChanged);
        }
        self.snapshot.linked_worktrees = new_linked_worktrees;
        self.snapshot.remote_upstream_url = update.remote_upstream_url;
        self.snapshot.remote_origin_url = update.remote_origin_url;
        self.snapshot.remote_default_branch = update.remote_default_branch.map(SharedString::from);

        let edits = update
            .removed_statuses
            .into_iter()
            .filter_map(|path| {
                Some(sum_tree::Edit::Remove(PathKey(
                    RelPath::from_unix_str(&path).log_err()?.into(),
                )))
            })
            .chain(
                update
                    .updated_statuses
                    .into_iter()
                    .filter_map(|updated_status| {
                        Some(sum_tree::Edit::Insert(updated_status.try_into().log_err()?))
                    }),
            )
            .collect::<Vec<_>>();
        if conflicts_changed || !edits.is_empty() {
            cx.emit(RepositoryEvent::StatusesChanged);
        }
        self.snapshot.statuses_by_path.edit(edits, ());

        if update.is_last_update {
            self.snapshot.scan_id = update.scan_id;
        }
        self.clear_pending_ops(cx);
        Ok(())
    }

    fn clear_pending_ops(&mut self, cx: &mut Context<Self>) {
        let updated = SumTree::from_iter(
            self.pending_ops.iter().filter_map(|ops| {
                let inner_ops: Vec<PendingOp> =
                    ops.ops.iter().filter(|op| op.running()).cloned().collect();
                if inner_ops.is_empty() {
                    None
                } else {
                    Some(PendingOps {
                        repo_path: ops.repo_path.clone(),
                        ops: inner_ops,
                    })
                }
            }),
            (),
        );

        if updated != self.pending_ops {
            cx.emit(RepositoryEvent::PendingOpsChanged {
                pending_ops: self.pending_ops.clone(),
            })
        }

        self.pending_ops = updated;
    }

    fn schedule_scan(
        &mut self,
        updates_tx: Option<mpsc::UnboundedSender<DownstreamUpdate>>,
        cx: &mut Context<Self>,
    ) {
        let this = cx.weak_entity();
        let _ = self.send_keyed_job(
            "schedule_scan",
            Some(GitJobKey::ReloadGitState),
            None,
            |state, mut cx| async move {
                log::debug!("run scheduled git status scan");

                let Some(this) = this.upgrade() else {
                    return Ok(());
                };
                let RepositoryState::Local(LocalRepositoryState { backend, .. }) = state else {
                    bail!("not a local repository")
                };
                let snapshot = compute_snapshot(this.clone(), backend.clone(), &mut cx).await;
                this.update(&mut cx, |this, cx| {
                    this.clear_pending_ops(cx);
                });
                if let Some(updates_tx) = updates_tx {
                    updates_tx
                        .unbounded_send(DownstreamUpdate::UpdateRepository(snapshot))
                        .ok();
                }
                Ok(())
            },
        );
    }

    fn spawn_local_git_worker(
        state: Shared<Task<Result<LocalRepositoryState, String>>>,
        cx: &mut Context<Self>,
    ) -> (mpsc::UnboundedSender<GitJob>, Task<()>) {
        let (job_tx, mut job_rx) = mpsc::unbounded::<GitJob>();

        let worker_task = cx.spawn(async move |this, cx| {
            let Some(state) = state.await.log_err() else {
                return;
            };
            if let Some(git_hosting_provider_registry) =
                cx.update(|cx| GitHostingProviderRegistry::try_global(cx))
            {
                git_hosting_providers::register_additional_providers(
                    git_hosting_provider_registry,
                    state.backend.clone(),
                )
                .await;
            }
            let state = RepositoryState::Local(state);
            let mut jobs = VecDeque::new();
            loop {
                while let Ok(next_job) = job_rx.try_recv() {
                    jobs.push_back(next_job);
                }

                if let Some(job) = jobs.pop_front() {
                    if let Some(current_key) = &job.key
                        && jobs
                            .iter()
                            .any(|other_job| other_job.key.as_ref() == Some(current_key))
                    {
                        let skipped_job_id = job.id;
                        this.update(cx, |repo, _| {
                            repo.job_debug_queue.mark_complete(
                                skipped_job_id,
                                job_debug_queue::CompletedJobStatus::Skipped,
                            );
                        })
                        .ok();
                        continue;
                    }
                    (job.job)(state.clone(), cx).await;
                } else if let Some(job) = job_rx.next().await {
                    jobs.push_back(job);
                } else {
                    break;
                }
            }
        });

        (job_tx, worker_task)
    }

    fn spawn_remote_git_worker(
        state: RemoteRepositoryState,
        cx: &mut Context<Self>,
    ) -> (mpsc::UnboundedSender<GitJob>, Task<()>) {
        let (job_tx, mut job_rx) = mpsc::unbounded::<GitJob>();

        let worker_task = cx.spawn(async move |this, cx| {
            let result: Result<()> = async {
                let state = RepositoryState::Remote(state);
                let mut jobs = VecDeque::new();
                loop {
                    while let Ok(next_job) = job_rx.try_recv() {
                        jobs.push_back(next_job);
                    }

                    if let Some(job) = jobs.pop_front() {
                        if let Some(current_key) = &job.key
                            && jobs
                                .iter()
                                .any(|other_job| other_job.key.as_ref() == Some(current_key))
                        {
                            let skipped_job_id = job.id;
                            this.update(cx, |repo, _| {
                                repo.job_debug_queue.mark_complete(
                                    skipped_job_id,
                                    job_debug_queue::CompletedJobStatus::Skipped,
                                );
                            })
                            .ok();
                            continue;
                        }
                        (job.job)(state.clone(), cx).await;
                    } else if let Some(job) = job_rx.next().await {
                        jobs.push_back(job);
                    } else {
                        break;
                    }
                }
                anyhow::Ok(())
            }
            .await;
            result.log_err();
        });

        (job_tx, worker_task)
    }

    fn load_staged_text(
        &mut self,
        buffer_id: BufferId,
        repo_path: RepoPath,
        cx: &App,
    ) -> Task<Result<Option<String>>> {
        let (result_tx, result_rx) = oneshot::channel();
        self.queue_diff_base_load(DiffBaseLoad {
            buffer_id,
            repo_path,
            kind: DiffBaseLoadKind::Staged(result_tx),
        });
        cx.spawn(|_: &mut AsyncApp| async move { result_rx.await? })
    }

    fn load_committed_text(
        &mut self,
        buffer_id: BufferId,
        repo_path: RepoPath,
        cx: &App,
    ) -> Task<Result<DiffBasesChange>> {
        let (result_tx, result_rx) = oneshot::channel();
        self.queue_diff_base_load(DiffBaseLoad {
            buffer_id,
            repo_path,
            kind: DiffBaseLoadKind::Committed(result_tx),
        });
        cx.spawn(|_: &mut AsyncApp| async move { result_rx.await? })
    }

    fn queue_diff_base_load(&mut self, load: DiffBaseLoad) {
        // Joining only the most recently queued job keeps loads ordered with other git jobs.
        let (next_job_id, loads) = &self.pending_diff_base_loads;
        if *next_job_id == self.job_id
            && let Some(loads) = loads.upgrade()
        {
            loads.borrow_mut().push(load);
            return;
        }
        // The job owns the only `Rc`, so its loads are canceled if it's dropped without running,
        // and no load can join once it starts.
        let loads = Rc::new(RefCell::new(vec![load]));
        let pending_loads = Rc::downgrade(&loads);
        let _ = self.send_job("load_diff_bases", None, move |state, cx| async move {
            let loads = Rc::into_inner(loads)
                .map(RefCell::into_inner)
                .unwrap_or_default();
            load_diff_bases(state, loads, cx).await;
        });
        self.pending_diff_base_loads = (self.job_id, pending_loads);
    }

    pub fn load_commit_template_text(
        &mut self,
    ) -> oneshot::Receiver<Result<Option<GitCommitTemplate>>> {
        let repository_id = self.snapshot.id;
        self.send_job(
            "load_commit_template_text",
            None,
            move |git_repo, _cx| async move {
                match git_repo {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        backend.load_commit_template().await
                    }
                    RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                        let response = client
                            .request(proto::LoadCommitTemplate {
                                project_id: project_id.to_proto(),
                                repository_id: repository_id.0,
                            })
                            .await?;
                        Ok(response
                            .template
                            .map(|template| GitCommitTemplate { template }))
                    }
                }
            },
        )
    }

    pub fn blame_buffer_at_revision(
        &mut self,
        path: RepoPath,
        revision: Oid,
        cx: &App,
    ) -> Task<Result<(String, git::blame::Blame)>> {
        let repository_id = self.snapshot.id;
        let rx = self.send_job("blame_buffer_at_revision", None, {
            let path = path.clone();
            move |state, _| async move {
                match state {
                    RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                        let content_task = backend
                            .load_revisions(vec![format!("{revision}:{}", path.as_unix_str())]);
                        let blame_task = backend.blame_at_revision(path.clone(), revision);
                        let (mut contents, blame) = futures::try_join!(content_task, blame_task)?;
                        let content = contents.pop().flatten().with_context(|| {
                            format!(
                                "cannot load {:?} at revision {revision}: the file is missing or binary",
                                path.as_ref()
                            )
                        })?;
                        let content = decode_git_text(content)?;
                        anyhow::Ok((content, blame))
                    }
                    RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                        let response = client
                            .request(proto::BlameBufferAtRevision {
                                project_id: project_id.to_proto(),
                                repository_id: repository_id.0,
                                path: path.as_unix_str().to_owned(),
                                revision: revision.to_string(),
                            })
                            .await?;
                        let blame = blame_from_proto(
                            response.entries,
                            response.messages,
                            response.tag_names,
                        );
                        Ok((response.content, blame))
                    }
                }
            }
        });
        cx.background_spawn(async move {
            let (content, blame) = rx.await??;
            anyhow::ensure!(
                !is_binary_content(content.as_bytes()),
                "cannot blame binary file {:?} at revision {revision}",
                path.as_ref()
            );
            Ok((content, blame))
        })
    }

    /// Bypasses the serial git job queue: blobs are content-addressed, so this read
    /// doesn't depend on the status snapshot, and a diff issues one per changed file.
    fn load_blob_content(&self, oid: Oid, cx: &App) -> Task<Result<String>> {
        let repository_id = self.snapshot.id;
        let repository_state = self.repository_state.clone();
        let object_read_limiter = self.object_read_limiter.clone();
        cx.background_spawn(async move {
            let _permit = object_read_limiter.acquire_arc().await;
            match repository_state.await.map_err(|err| anyhow::anyhow!(err))? {
                RepositoryState::Local(LocalRepositoryState { backend, .. }) => {
                    decode_git_text(backend.load_blob_content(oid).await?)
                }
                RepositoryState::Remote(RemoteRepositoryState { client, project_id }) => {
                    let response = client
                        .request(proto::GetBlobContent {
                            project_id: project_id.to_proto(),
                            repository_id: repository_id.0,
                            oid: oid.to_string(),
                        })
                        .await?;
                    Ok(response.content)
                }
            }
        })
    }

    fn paths_changed(
        &mut self,
        paths: Vec<RepoPath>,
        updates_tx: Option<mpsc::UnboundedSender<DownstreamUpdate>>,
        cx: &mut Context<Self>,
    ) {
        if !paths.is_empty() {
            self.paths_needing_status_update.push(paths);
        }

        let this = cx.weak_entity();
        let _ = self.send_keyed_job(
            "paths_changed",
            Some(GitJobKey::RefreshStatuses),
            None,
            |state, mut cx| async move {
                let (prev_snapshot, changed_paths) = this.update(&mut cx, |this, _| {
                    (
                        this.snapshot.clone(),
                        mem::take(&mut this.paths_needing_status_update),
                    )
                })?;
                let RepositoryState::Local(LocalRepositoryState { backend, .. }) = state else {
                    bail!("not a local repository")
                };

                if changed_paths.is_empty() {
                    return Ok(());
                }

                let has_head = prev_snapshot.head_commit.is_some();

                let changed_path_statuses = cx
                    .background_spawn(async move {
                        let changed_paths =
                            GitStore::limit_repo_paths(GitStore::coalesce_repo_paths(
                                changed_paths
                                    .into_iter()
                                    .flatten()
                                    .collect::<BTreeSet<_>>()
                                    .into_iter()
                                    .collect(),
                            ));
                        let changed_paths_vec = changed_paths.iter().cloned().collect::<Vec<_>>();

                        let status_task = backend.status(&changed_paths_vec);
                        let diff_stat_future = |diff| {
                            if has_head {
                                backend.diff_stat(diff, &changed_paths_vec)
                            } else {
                                future::ready(Ok(status::GitDiffStat::default())).boxed()
                            }
                        };

                        let (statuses, diff_stats, staged_diff_stats, unstaged_diff_stats) =
                            futures::future::try_join4(
                                status_task,
                                diff_stat_future(DiffStatType::HeadToWorktree),
                                diff_stat_future(DiffStatType::HeadToIndex),
                                diff_stat_future(DiffStatType::IndexToWorktree),
                            )
                            .await?;

                        let diff_stats: HashMap<RepoPath, DiffStat> =
                            HashMap::from_iter(diff_stats.entries.into_iter().cloned());
                        let staged_diff_stats: HashMap<RepoPath, DiffStat> =
                            HashMap::from_iter(staged_diff_stats.entries.into_iter().cloned());
                        let unstaged_diff_stats: HashMap<RepoPath, DiffStat> =
                            HashMap::from_iter(unstaged_diff_stats.entries.into_iter().cloned());

                        let mut changed_path_statuses = Vec::new();
                        let prev_statuses = prev_snapshot.statuses_by_path.clone();
                        let current_status_paths = statuses
                            .entries
                            .iter()
                            .map(|(repo_path, _)| repo_path.clone())
                            .collect::<BTreeSet<_>>();

                        for path in &changed_paths {
                            let mut cursor = prev_statuses.cursor::<PathProgress>(());
                            cursor.seek_forward(&PathTarget::Path(path), Bias::Left);
                            while let Some(entry) = cursor.item() {
                                if !entry.repo_path.starts_with(path) {
                                    break;
                                }

                                if !current_status_paths.contains(&entry.repo_path) {
                                    changed_path_statuses.push(Edit::Remove(PathKey(
                                        entry.repo_path.as_ref().clone(),
                                    )));
                                }
                                cursor.next();
                            }
                        }

                        let mut cursor = prev_statuses.cursor::<PathProgress>(());

                        for (repo_path, status) in &*statuses.entries {
                            let current_diff_stat = diff_stats.get(repo_path).copied();
                            let current_staged_diff_stat =
                                staged_diff_stats.get(repo_path).copied();
                            let current_unstaged_diff_stat =
                                unstaged_diff_stats.get(repo_path).copied();

                            if cursor.seek_forward(&PathTarget::Path(repo_path), Bias::Left)
                                && cursor.item().is_some_and(|entry| {
                                    entry.status == *status
                                        && entry.diff_stat == current_diff_stat
                                        && entry.staged_diff_stat == current_staged_diff_stat
                                        && entry.unstaged_diff_stat == current_unstaged_diff_stat
                                })
                            {
                                continue;
                            }

                            changed_path_statuses.push(Edit::Insert(StatusEntry {
                                repo_path: repo_path.clone(),
                                status: *status,
                                diff_stat: current_diff_stat,
                                staged_diff_stat: current_staged_diff_stat,
                                unstaged_diff_stat: current_unstaged_diff_stat,
                            }));
                        }
                        anyhow::Ok(changed_path_statuses)
                    })
                    .await?;

                this.update(&mut cx, |this, cx| {
                    if !changed_path_statuses.is_empty() {
                        cx.emit(RepositoryEvent::StatusesChanged);
                        this.snapshot
                            .statuses_by_path
                            .edit(changed_path_statuses, ());
                        this.snapshot.scan_id += 1;
                    }

                    if let Some(updates_tx) = updates_tx {
                        updates_tx
                            .unbounded_send(DownstreamUpdate::UpdateRepository(
                                this.snapshot.clone(),
                            ))
                            .ok();
                    }
                })
            },
        );
    }

    /// currently running git command and when it started
    pub fn current_job(&self) -> Option<JobInfo> {
        self.active_jobs.values().next().cloned()
    }

    pub fn job_debug_queue(&self) -> &job_debug_queue::GitJobDebugQueue {
        &self.job_debug_queue
    }

    pub fn barrier(&mut self) -> oneshot::Receiver<()> {
        self.send_job("barrier", None, |_, _| async {})
    }

    fn spawn_job_with_tracking<AsyncFn>(
        &mut self,
        paths: Vec<RepoPath>,
        git_status: pending_op::GitStatus,
        cx: &mut Context<Self>,
        f: AsyncFn,
    ) -> Task<Result<()>>
    where
        AsyncFn: AsyncFnOnce(WeakEntity<Repository>, &mut AsyncApp) -> Result<()> + 'static,
    {
        let ids = self.new_pending_ops_for_paths(paths, git_status);

        cx.spawn(async move |this, cx| {
            let (job_status, result) = match f(this.clone(), cx).await {
                Ok(()) => (pending_op::JobStatus::Finished, Ok(())),
                Err(err) if err.is::<Canceled>() => (pending_op::JobStatus::Skipped, Ok(())),
                Err(err) => (pending_op::JobStatus::Error, Err(err)),
            };

            this.update(cx, |this, _| {
                let mut edits = Vec::with_capacity(ids.len());
                for (id, entry) in ids {
                    if let Some(mut ops) = this
                        .pending_ops
                        .get(&PathKey(entry.as_ref().clone()), ())
                        .cloned()
                    {
                        if let Some(op) = ops.op_by_id_mut(id) {
                            op.job_status = job_status;
                        }
                        edits.push(sum_tree::Edit::Insert(ops));
                    }
                }
                this.pending_ops.edit(edits, ());
            })?;

            result
        })
    }

    fn new_pending_ops_for_paths(
        &mut self,
        paths: Vec<RepoPath>,
        git_status: pending_op::GitStatus,
    ) -> Vec<(PendingOpId, RepoPath)> {
        let mut edits = Vec::with_capacity(paths.len());
        let mut ids = Vec::with_capacity(paths.len());
        for path in paths {
            let mut ops = self
                .pending_ops
                .get(&PathKey(path.as_ref().clone()), ())
                .cloned()
                .unwrap_or_else(|| PendingOps::new(&path));
            let id = ops.max_id() + 1;
            ops.ops.push(PendingOp {
                id,
                git_status,
                job_status: pending_op::JobStatus::Running,
            });
            edits.push(sum_tree::Edit::Insert(ops));
            ids.push((id, path));
        }
        self.pending_ops.edit(edits, ());
        ids
    }

    pub fn access(&self, cx: &App) -> Task<Result<GitAccess>> {
        let repository_state = self.repository_state.clone();
        cx.background_spawn(async move {
            match repository_state.await.map_err(|error| anyhow!(error))? {
                // TODO: Correctly handle remote repositories, where the user
                // that's running the Zed remote may not own the `.git/`
                // directory. For now we just return `GitAccess::Yes` so that
                // remoting continues working as expected.
                RepositoryState::Remote(..) => Ok(GitAccess::Yes),
                RepositoryState::Local(state) => state.backend.check_access().await,
            }
        })
    }

    pub fn default_remote_url(&self) -> Option<String> {
        self.remote_upstream_url
            .clone()
            .or(self.remote_origin_url.clone())
    }
}

fn format_job_key(key: &GitJobKey) -> SharedString {
    match key {
        GitJobKey::WriteIndex(paths) => {
            let paths_str: Vec<_> = paths
                .iter()
                .map(|p| {
                    let rel: &RelPath = p;
                    rel.display(PathStyle::local())
                })
                .collect();
            format!("WriteIndex({})", paths_str.join(", ")).into()
        }
        GitJobKey::ReloadBufferDiffBases => "ReloadBufferDiffBases".into(),
        GitJobKey::RefreshStatuses => "RefreshStatuses".into(),
        GitJobKey::ReloadGitState => "ReloadGitState".into(),
    }
}

/// If `path` is a git linked worktree checkout, resolves it to the main
/// repository's identity path. For regular linked worktrees this is the main
/// repository's working directory; for linked worktrees backed by a bare repo
/// such as `.bare`, this is the parent project directory users think of as the
/// repository root. Returns `None` if `path` is a normal repository, not a git
/// repo, or if resolution fails.
///
/// Resolution works by:
/// 1. Reading the `.git` file to get the `gitdir:` pointer
/// 2. Following that to the worktree-specific git directory
/// 3. Reading the `commondir` file to find the shared `.git` directory
/// 4. Deriving the main repo's identity path from the common dir
pub async fn resolve_git_worktree_to_main_repo(fs: &dyn Fs, path: &Path) -> Option<PathBuf> {
    let dot_git = path.join(".git");
    let metadata = fs.metadata(&dot_git).await.ok()??;
    if metadata.is_dir {
        return None; // Normal repo, not a linked worktree
    }
    // It's a .git file — parse the gitdir: pointer
    let content = fs.load(&dot_git).await.ok()?;
    let gitdir_rel = content.strip_prefix("gitdir:")?.trim();
    let gitdir_abs = fs.canonicalize(&path.join(gitdir_rel)).await.ok()?;
    // Submodules also use a `.git` file, but they are independent projects whose
    // identity is their own working directory (`path`), not the superproject's
    // `.git/modules/<name>` git dir. Leave them unresolved.
    if is_submodule_git_dir(&gitdir_abs) {
        return None;
    }
    // Read commondir to find the main .git directory
    let commondir_content = fs.load(&gitdir_abs.join("commondir")).await.ok()?;
    let common_dir = fs
        .canonicalize(&gitdir_abs.join(commondir_content.trim()))
        .await
        .ok()?;
    Some(repo_identity_path(&common_dir, PathStyle::local()).to_path_buf())
}

/// Validates that the resolved worktree directory is acceptable:
/// - The setting must not be an absolute path.
/// - The resolved path must be either a subdirectory of the working
///   directory or a subdirectory of its parent (i.e., a sibling).
///
/// Returns `Ok(resolved_path)` or an error with a user-facing message.
pub fn worktrees_directory_for_repo(
    repository_anchor_path: &Path,
    worktree_directory_setting: &str,
    path_style: PathStyle,
) -> Result<PathBuf> {
    // Check the original setting before trimming, since a path like "///"
    // is absolute but becomes "" after stripping trailing separators.
    // Use `has_root` here because `/tmp/worktrees` is also not a relative path
    if path_style.has_root(Path::new(worktree_directory_setting)) {
        anyhow::bail!(
            "git.worktree_directory must be a relative path, got: {worktree_directory_setting:?}"
        );
    }

    if worktree_directory_setting.is_empty() {
        anyhow::bail!("git.worktree_directory must not be empty");
    }

    let trimmed = worktree_directory_setting.trim_end_matches(['/', '\\']);
    if trimmed == ".." {
        anyhow::bail!("git.worktree_directory must not be \"..\" (use \"../some-name\" instead)");
    }

    let resolved = path_style.normalize_lexically(path_style.join(repository_anchor_path, trimmed));
    let resolved = if path_style.starts_with(resolved.as_path(), repository_anchor_path) {
        resolved
    } else if let Some(repo_dir_name) = path_style.file_name(repository_anchor_path) {
        path_style.normalize_lexically(path_style.join(&resolved, repo_dir_name))
    } else {
        resolved
    };

    let parent = path_style
        .parent(repository_anchor_path)
        .unwrap_or(repository_anchor_path);

    if !path_style.starts_with(resolved.as_path(), parent) {
        anyhow::bail!(
            "git.worktree_directory resolved to {resolved:?}, which is outside \
             the project root and its parent directory. It must resolve to a \
             subdirectory of {repository_anchor_path:?} or a sibling of it."
        );
    }

    Ok(resolved)
}

async fn remove_empty_managed_worktree_ancestors(fs: &dyn Fs, child_path: &Path, base_path: &Path) {
    let mut current = child_path;
    while let Some(parent) = current.parent() {
        if parent == base_path {
            break;
        }
        if !parent.starts_with(base_path) {
            break;
        }

        let result = fs
            .remove_dir(
                parent,
                RemoveOptions {
                    recursive: false,
                    ignore_if_not_exists: true,
                },
            )
            .await;

        match result {
            Ok(()) => {
                log::info!(
                    "Removed empty managed worktree directory: {}",
                    parent.display()
                );
            }
            Err(error) => {
                log::debug!(
                    "Stopped removing managed worktree parent directories at {}: {error}",
                    parent.display()
                );
                break;
            }
        }

        current = parent;
    }
}

/// Returns the repository's identity path given its common Git directory.
///
/// This is the canonical, on-disk path used for project grouping and as the
/// basis for display names. The goal is to return the directory the user
/// thinks of as "the project":
///
/// - If `common_dir`'s last component starts with `.` (e.g. `.git` for a
///   normal checkout, or `.bare` for a bare clone), the parent directory is
///   returned. Both of these are internal Git directories; the parent is the
///   meaningful project root.
/// - Otherwise (e.g. `zed.git` for a bare clone), `common_dir` itself is
///   returned — it is already a meaningful on-disk path.
pub fn repo_identity_path(common_dir: &Path, path_style: PathStyle) -> &Path {
    let is_dot_entry = path_style
        .file_name(common_dir)
        .is_some_and(|n| n.to_string_lossy().starts_with('.'));
    if is_dot_entry {
        path_style.parent(common_dir).unwrap_or(common_dir)
    } else {
        common_dir
    }
}

/// Returns a short name for a linked worktree suitable for UI display
///
/// Uses the main worktree path to come up with a short name that disambiguates
/// the linked worktree from the main worktree.
pub fn linked_worktree_short_name(
    main_worktree_path: &Path,
    linked_worktree_path: &Path,
    path_style: PathStyle,
) -> Option<SharedString> {
    if main_worktree_path == linked_worktree_path {
        return None;
    }

    let project_name = path_style.file_name(main_worktree_path)?.to_str()?;
    let directory_name = path_style.file_name(linked_worktree_path)?.to_str()?;
    let name = if directory_name != project_name {
        directory_name.to_string()
    } else {
        let parent = path_style.parent(linked_worktree_path)?;
        path_style.file_name(parent)?.to_str()?.to_string()
    };
    Some(name.into())
}

pub fn delta_checkout_short_name(
    clone: &DeltaClone,
    folder_path: &Path,
    path_style: PathStyle,
) -> Option<SharedString> {
    let folder_path = clone.checkout_path.as_deref().unwrap_or(folder_path);
    let namespace = path_style
        .parent(&clone.path)
        .and_then(|clone_parent| path_style.file_name(clone_parent))
        .and_then(|namespace| namespace.to_str());
    let clone_directory_name = path_style.file_name(&clone.path)?.to_str()?;
    let clone_name = Some(clone_directory_name.trim_suffix(git::DOT_GIT))
        .filter(|clone_name| !clone_name.is_empty());
    let is_primary_checkout = !clone.is_linked_worktree && clone.checkout_path.is_some();
    let linked_name = if !is_primary_checkout {
        let folder_name = path_style.file_name(folder_path)?.to_str()?;
        let repository_names = [
            clone_name,
            path_style
                .file_name(repo_identity_path(&clone.path, path_style))
                .and_then(|name| name.to_str()),
        ];
        let parent_name = path_style
            .parent(folder_path)
            .and_then(|folder_parent| path_style.file_name(folder_parent))
            .and_then(|parent_name| parent_name.to_str())
            .filter(|_| repository_names.contains(&Some(folder_name)));
        Some(match parent_name {
            Some(parent_name) => format!("{parent_name}/{folder_name}"),
            None => folder_name.to_string(),
        })
    } else {
        None
    };
    let is_in_namespace_folder = is_primary_checkout
        && namespace.is_some_and(|namespace| {
            std::iter::successors(Some(folder_path), |path| path_style.parent(path)).any(|path| {
                path_style.file_name(path).and_then(|name| name.to_str()) == Some(namespace)
            })
        });
    let name = [
        namespace,
        // Delta appends `-2`, `-3`, … to a mount path that is taken, so that suffix tells two checkouts of one namespace apart.
        clone_name
            .filter(|clone_name| !is_in_namespace_folder || is_numbered_mount_name(clone_name)),
        linked_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join("/");
    (!name.is_empty()).then(|| name.into())
}

pub async fn discover_root_repository_group_path(
    folder_path: &Path,
    fs: &dyn Fs,
) -> Option<PathBuf> {
    let metadata = worktree::discover_confirmed_root_repo_metadata(folder_path, fs).await?;
    Some(
        root_repository_group_path(
            folder_path,
            &metadata.common_dir,
            metadata.is_linked_worktree,
            metadata.source_common_dir.as_deref(),
            PathStyle::local(),
        )
        .to_path_buf(),
    )
}

pub struct DeltaCheckout {
    pub clone: DeltaClone,
    pub repository_dir: Arc<Path>,
    pub is_delta_clone: bool,
}

pub async fn discover_delta_checkouts(
    source_common_dir: &Path,
    listed_common_dir: Option<&Path>,
    fs: &dyn Fs,
) -> Vec<DeltaCheckout> {
    let Ok(source_common_dir) = fs.canonicalize(source_common_dir).await else {
        return Vec::new();
    };
    let listed_common_dir = match listed_common_dir {
        Some(listed_common_dir) => Some(
            fs.canonicalize(listed_common_dir)
                .await
                .unwrap_or_else(|_| listed_common_dir.to_path_buf()),
        ),
        None => None,
    };
    let source_common_dir = source_common_dir.as_path();
    let repository_path = repo_identity_path(source_common_dir, PathStyle::local());
    let is_dot_git = source_common_dir.file_name() == Some(OsStr::new(".git"));
    let store_root = if is_dot_git {
        source_common_dir.parent().unwrap_or(source_common_dir)
    } else {
        source_common_dir
    };
    let mut store_paths = vec![store_root.join(".delta").join("worktrees")];
    let is_managed_repositories =
        |path: &Path| path.file_name() == Some(OsStr::new("managed-repositories"));
    let managed_root = if is_dot_git {
        None
    } else if source_common_dir
        .parent()
        .is_some_and(is_managed_repositories)
    {
        Some(source_common_dir)
    } else {
        source_common_dir
            .parent()
            .filter(|parent| parent.parent().is_some_and(is_managed_repositories))
    };
    if let Some(managed_root) = managed_root
        && let Some(store_directory) = managed_root.parent().and_then(Path::parent)
    {
        store_paths.push(managed_root.join("worktrees"));
        store_paths.push(store_directory.join("worktrees"));
        if let Some(base_directory) = store_directory.parent() {
            store_paths.push(base_directory.join("worktrees"));
        }
    }
    let checkout_paths = read_store_entries(&store_paths, fs).await;
    let mut delta_checkouts = verified_delta_checkouts(checkout_paths, &repository_path, fs).await;
    let mut registry_paths = delta_checkouts
        .iter()
        .map(|checkout| checkout.clone.path.as_path())
        .chain([source_common_dir])
        .filter(|registry_path| listed_common_dir.as_deref() != Some(*registry_path))
        .collect::<Vec<_>>();
    registry_paths.sort();
    registry_paths.dedup();
    let registered_paths = read_registered_worktrees(&registry_paths, fs).await;
    delta_checkouts.retain(is_in_its_clone_slot);
    delta_checkouts.extend(verified_delta_checkouts(registered_paths, &repository_path, fs).await);
    delta_checkouts.retain(|checkout| {
        !checkout.clone.is_linked_worktree
            || listed_common_dir.as_deref() != Some(checkout.clone.path.as_path())
    });
    delta_checkouts.sort_by(|a, b| a.clone.checkout_path.cmp(&b.clone.checkout_path));
    delta_checkouts.dedup_by(|a, b| a.clone.checkout_path == b.clone.checkout_path);
    delta_checkouts
}

const MAX_CONCURRENT_STORE_PROBES: usize = 16;

async fn read_store_entries(store_paths: &[PathBuf], fs: &dyn Fs) -> Vec<PathBuf> {
    let namespace_paths = future::join_all(store_paths.iter().map(|store_path| async move {
        let is_redirected = fs
            .canonicalize(store_path)
            .await
            .is_ok_and(|canonical_path| canonical_path != *store_path);
        read_directory_paths(store_path, is_redirected, fs).await
    }))
    .await;
    stream::iter(namespace_paths.into_iter().flatten())
        .map(|namespace_path| async move { read_directory_paths(&namespace_path, false, fs).await })
        .buffer_unordered(MAX_CONCURRENT_STORE_PROBES)
        .flat_map(stream::iter)
        .collect()
        .await
}

fn is_in_its_clone_slot(checkout: &DeltaCheckout) -> bool {
    let Some(checkout_path) = checkout.clone.checkout_path.as_deref() else {
        return false;
    };
    let (Some(name), Some(namespace)) = (
        checkout_path.file_name(),
        checkout_path.parent().and_then(Path::file_name),
    ) else {
        return false;
    };
    let mut clone_name = name.to_os_string();
    clone_name.push(".git");
    checkout.clone.path.file_name() == Some(clone_name.as_os_str())
        && checkout.clone.path.parent().and_then(Path::file_name) == Some(namespace)
}

async fn read_registered_worktrees(registry_paths: &[&Path], fs: &dyn Fs) -> Vec<PathBuf> {
    let entry_paths = future::join_all(registry_paths.iter().map(|registry_path| async move {
        read_directory_paths(&registry_path.join("worktrees"), false, fs).await
    }))
    .await;
    future::join_all(
        entry_paths
            .into_iter()
            .flatten()
            .map(|entry_path| async move {
                let gitdir_path = entry_path.join("gitdir");
                if !fs.is_file(&gitdir_path).await {
                    return None;
                }
                let gitdir = fs.load(&gitdir_path).await.ok()?;
                let dot_git_path = entry_path.join(gitdir.trim_end());
                Some(match dot_git_path.file_name() {
                    Some(name) if name == OsStr::new(".git") => {
                        dot_git_path.parent()?.to_path_buf()
                    }
                    _ => dot_git_path,
                })
            }),
    )
    .await
    .into_iter()
    .flatten()
    .collect()
}

async fn verified_delta_checkouts(
    checkout_paths: Vec<PathBuf>,
    repository_path: &Path,
    fs: &dyn Fs,
) -> Vec<DeltaCheckout> {
    stream::iter(checkout_paths)
        .map(|checkout_path| async move {
            let checkout_path = fs.canonicalize(&checkout_path).await.ok()?;
            let metadata =
                worktree::discover_confirmed_root_repo_metadata(&checkout_path, fs).await?;
            if metadata.source_common_dir.is_none() && !metadata.is_linked_worktree {
                return None;
            }
            let group_path = root_repository_group_path(
                &checkout_path,
                &metadata.common_dir,
                metadata.is_linked_worktree,
                metadata.source_common_dir.as_deref(),
                PathStyle::local(),
            );
            if group_path != repository_path {
                return None;
            }
            Some(DeltaCheckout {
                clone: DeltaClone {
                    path: metadata.common_dir.to_path_buf(),
                    is_linked_worktree: metadata.is_linked_worktree,
                    checkout_path: Some(checkout_path),
                },
                repository_dir: metadata.repository_dir,
                is_delta_clone: metadata.source_common_dir.is_some(),
            })
        })
        .buffer_unordered(MAX_CONCURRENT_STORE_PROBES)
        .filter_map(future::ready)
        .collect()
        .await
}

async fn read_directory_paths(
    directory_path: &Path,
    delta_names_only: bool,
    fs: &dyn Fs,
) -> Vec<PathBuf> {
    if !fs.is_dir(directory_path).await {
        return Vec::new();
    }
    let entries = match fs.read_dir(directory_path).await {
        Ok(entries) => entries,
        Err(error) => {
            log::debug!("reading Delta checkouts in {directory_path:?}: {error:#}");
            return Vec::new();
        }
    };
    let entries = entries
        .filter_map(|entry| {
            future::ready(entry.ok().filter(|entry| {
                !delta_names_only || entry.file_name().is_some_and(is_delta_directory_name)
            }))
        })
        .collect::<Vec<_>>()
        .await;
    stream::iter(entries)
        .map(|entry| async move { is_plain_directory(&entry, fs).await.then_some(entry) })
        .buffer_unordered(MAX_CONCURRENT_STORE_PROBES)
        .filter_map(future::ready)
        .collect()
        .await
}

async fn is_plain_directory(path: &Path, fs: &dyn Fs) -> bool {
    fs.read_link(path).await.is_err() && fs.is_dir(path).await
}

fn is_delta_directory_name(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        name.len() == 12
            && name
                .bytes()
                .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte))
    })
}

pub(crate) fn root_repository_group_path<'a>(
    folder_path: &'a Path,
    common_dir: &'a Path,
    is_linked_worktree: bool,
    source_common_dir: Option<&'a Path>,
    path_style: PathStyle,
) -> &'a Path {
    if is_submodule_git_dir(common_dir) {
        return folder_path;
    }
    let repository_path = repo_identity_path(common_dir, path_style);
    if !is_linked_worktree
        && repository_path != folder_path
        && folder_path.starts_with(repository_path)
    {
        return folder_path;
    }
    source_common_dir.map_or(repository_path, |source_common_dir| {
        repo_identity_path(source_common_dir, path_style)
    })
}

fn is_numbered_mount_name(name: &str) -> bool {
    name.rsplit_once('-').is_some_and(|(_, number)| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

async fn get_permalink_in_rust_registry_src(
    fs: &dyn Fs,
    provider_registry: Arc<GitHostingProviderRegistry>,
    path: PathBuf,
    selection: Range<u32>,
) -> Result<url::Url> {
    #[derive(Deserialize)]
    struct CargoVcsGit {
        sha1: String,
    }

    #[derive(Deserialize)]
    struct CargoVcsInfo {
        git: CargoVcsGit,
        path_in_vcs: String,
    }

    #[derive(Deserialize)]
    struct CargoPackage {
        repository: String,
    }

    #[derive(Deserialize)]
    struct CargoToml {
        package: CargoPackage,
    }

    let mut cargo_vcs_info = None;
    for dir in path.ancestors().skip(1) {
        if let Ok(json) = fs.load(&dir.join(".cargo_vcs_info.json")).await {
            cargo_vcs_info = Some((dir, json));
            break;
        }
    }
    let Some((dir, cargo_vcs_info_json)) = cargo_vcs_info else {
        bail!("No .cargo_vcs_info.json found in parent directories")
    };
    let cargo_vcs_info = serde_json::from_str::<CargoVcsInfo>(&cargo_vcs_info_json)?;
    let cargo_toml = fs.load(&dir.join("Cargo.toml")).await?;
    let manifest = toml::from_str::<CargoToml>(&cargo_toml)?;
    let (provider, remote) = parse_git_remote_url(provider_registry, &manifest.package.repository)
        .context("parsing package.repository field of manifest")?;
    let path = PathBuf::from(cargo_vcs_info.path_in_vcs).join(path.strip_prefix(dir).unwrap());
    let permalink = provider.build_permalink(
        remote,
        BuildPermalinkParams::new(
            &cargo_vcs_info.git.sha1,
            &RepoPath::from_rel_path(
                &RelPath::new(&path, PathStyle::local()).context("invalid path")?,
            ),
            Some(selection),
        ),
    );
    Ok(permalink)
}

fn serialize_blame_buffer_response(blame: Option<git::blame::Blame>) -> proto::BlameBufferResponse {
    let Some(blame) = blame else {
        return proto::BlameBufferResponse {
            blame_response: None,
        };
    };

    let entries = blame
        .entries
        .into_iter()
        .map(serialize_blame_entry)
        .collect::<Vec<_>>();
    let messages = serialize_commit_messages(blame.messages);
    let tag_names = serialize_commit_tag_names(blame.tag_names);

    proto::BlameBufferResponse {
        blame_response: Some(proto::blame_buffer_response::BlameResponse {
            entries,
            messages,
            tag_names,
        }),
    }
}

fn serialize_blame_entry(entry: git::blame::BlameEntry) -> proto::BlameEntry {
    proto::BlameEntry {
        sha: entry.sha.as_bytes().into(),
        start_line: entry.range.start,
        end_line: entry.range.end,
        original_line_number: entry.original_line_number,
        author: entry.author,
        author_mail: entry.author_mail,
        author_time: entry.author_time,
        author_tz: entry.author_tz,
        committer: entry.committer_name,
        committer_mail: entry.committer_email,
        committer_time: entry.committer_time,
        committer_tz: entry.committer_tz,
        summary: entry.summary,
        previous: entry.previous,
        filename: entry.filename,
        boundary: entry.boundary,
    }
}

fn deserialize_blame_entry(entry: proto::BlameEntry) -> Option<git::blame::BlameEntry> {
    Some(git::blame::BlameEntry {
        sha: git::Oid::from_bytes(&entry.sha).ok()?,
        range: entry.start_line..entry.end_line,
        original_line_number: entry.original_line_number,
        committer_name: entry.committer,
        committer_time: entry.committer_time,
        committer_tz: entry.committer_tz,
        committer_email: entry.committer_mail,
        author: entry.author,
        author_mail: entry.author_mail,
        author_time: entry.author_time,
        author_tz: entry.author_tz,
        summary: entry.summary,
        previous: entry.previous,
        filename: entry.filename,
        boundary: entry.boundary,
    })
}

fn serialize_commit_messages(messages: HashMap<git::Oid, String>) -> Vec<proto::CommitMessage> {
    messages
        .into_iter()
        .map(|(oid, message)| proto::CommitMessage {
            oid: oid.as_bytes().into(),
            message,
        })
        .collect()
}

fn deserialize_commit_message(message: proto::CommitMessage) -> Option<(git::Oid, String)> {
    Some((git::Oid::from_bytes(&message.oid).ok()?, message.message))
}

fn serialize_commit_tag_names(
    tag_names: HashMap<git::Oid, Vec<String>>,
) -> Vec<proto::CommitTagNames> {
    tag_names
        .into_iter()
        .map(|(oid, tag_names)| proto::CommitTagNames {
            oid: oid.as_bytes().into(),
            tag_names,
        })
        .collect()
}

fn deserialize_commit_tag_names(
    tag_names: proto::CommitTagNames,
) -> Option<(git::Oid, Vec<String>)> {
    Some((
        git::Oid::from_bytes(&tag_names.oid).ok()?,
        tag_names.tag_names,
    ))
}

fn blame_from_proto(
    entries: Vec<proto::BlameEntry>,
    messages: Vec<proto::CommitMessage>,
    tag_names: Vec<proto::CommitTagNames>,
) -> git::blame::Blame {
    git::blame::Blame {
        entries: entries
            .into_iter()
            .filter_map(deserialize_blame_entry)
            .collect(),
        messages: messages
            .into_iter()
            .filter_map(deserialize_commit_message)
            .collect(),
        tag_names: tag_names
            .into_iter()
            .filter_map(deserialize_commit_tag_names)
            .collect(),
    }
}

fn deserialize_blame_buffer_response(
    response: proto::BlameBufferResponse,
) -> Option<git::blame::Blame> {
    let response = response.blame_response?;
    Some(blame_from_proto(
        response.entries,
        response.messages,
        response.tag_names,
    ))
}

fn log_source_to_proto(log_source: &LogSource) -> proto::GitLogSource {
    proto::GitLogSource {
        source: Some(match log_source {
            LogSource::All => proto::git_log_source::Source::All(proto::GitLogSourceAll {}),
            LogSource::Branch(branch) => proto::git_log_source::Source::Branch(branch.to_string()),
            LogSource::Sha(sha) => proto::git_log_source::Source::Sha(sha.to_string()),
            LogSource::Path(path) => {
                proto::git_log_source::Source::Path(path.as_unix_str().to_owned())
            }
        }),
    }
}

fn log_source_from_proto(log_source: proto::GitLogSource) -> Result<LogSource> {
    match log_source
        .source
        .context("git log source is missing source")?
    {
        proto::git_log_source::Source::All(_) => Ok(LogSource::All),
        proto::git_log_source::Source::Branch(branch) => Ok(LogSource::Branch(branch.into())),
        proto::git_log_source::Source::Sha(sha) => Ok(LogSource::Sha(Oid::from_str(&sha)?)),
        proto::git_log_source::Source::Path(path) => {
            Ok(LogSource::Path(RepoPath::from_proto(&path)?))
        }
    }
}

fn log_order_to_proto(log_order: LogOrder) -> i32 {
    match log_order {
        LogOrder::DateOrder => proto::get_initial_graph_data::LogOrder::DateOrder as i32,
        LogOrder::TopoOrder => proto::get_initial_graph_data::LogOrder::TopoOrder as i32,
        LogOrder::AuthorDateOrder => {
            proto::get_initial_graph_data::LogOrder::AuthorDateOrder as i32
        }
        LogOrder::ReverseChronological => {
            proto::get_initial_graph_data::LogOrder::ReverseChronological as i32
        }
    }
}

fn log_order_from_proto(log_order: proto::get_initial_graph_data::LogOrder) -> LogOrder {
    match log_order {
        proto::get_initial_graph_data::LogOrder::DateOrder => LogOrder::DateOrder,
        proto::get_initial_graph_data::LogOrder::TopoOrder => LogOrder::TopoOrder,
        proto::get_initial_graph_data::LogOrder::AuthorDateOrder => LogOrder::AuthorDateOrder,
        proto::get_initial_graph_data::LogOrder::ReverseChronological => {
            LogOrder::ReverseChronological
        }
    }
}

fn initial_graph_commit_to_proto(commit: &InitialGraphCommitData) -> proto::InitialGraphCommit {
    proto::InitialGraphCommit {
        sha: commit.sha.to_string(),
        parents: commit
            .parents
            .iter()
            .map(|parent| parent.to_string())
            .collect(),
        ref_names: commit
            .ref_names
            .iter()
            .map(|ref_name| ref_name.to_string())
            .collect(),
    }
}

fn initial_graph_commit_from_proto(
    commit: proto::InitialGraphCommit,
) -> Result<Arc<InitialGraphCommitData>> {
    let sha = Oid::from_str(&commit.sha)?;
    let mut parents = SmallVec::with_capacity(commit.parents.len());
    for parent in &commit.parents {
        parents.push(Oid::from_str(parent)?);
    }
    Ok(Arc::new(InitialGraphCommitData {
        sha,
        parents,
        ref_names: commit
            .ref_names
            .into_iter()
            .map(SharedString::from)
            .collect(),
    }))
}

fn commit_data_to_proto(commit: &CommitData) -> proto::CommitData {
    proto::CommitData {
        sha: commit.sha.to_string(),
        parents: commit.parents.iter().map(|p| p.to_string()).collect(),
        author_name: commit.author_name.to_string(),
        author_email: commit.author_email.to_string(),
        commit_timestamp: commit.commit_timestamp,
        subject: commit.subject.to_string(),
        message: commit.message.to_string(),
    }
}

fn commit_data_from_proto(commit: proto::CommitData) -> Result<CommitData> {
    let sha = Oid::from_str(&commit.sha)?;
    let mut parents = SmallVec::with_capacity(commit.parents.len());
    for parent in &commit.parents {
        parents.push(Oid::from_str(parent)?);
    }
    Ok(CommitData {
        sha,
        parents,
        author_name: SharedString::from(commit.author_name),
        author_email: SharedString::from(commit.author_email),
        commit_timestamp: commit.commit_timestamp,
        subject: SharedString::from(commit.subject),
        message: SharedString::from(commit.message),
    })
}

fn branch_to_proto(branch: &git::repository::Branch) -> proto::Branch {
    proto::Branch {
        is_head: branch.is_head,
        ref_name: branch.ref_name.to_string(),
        unix_timestamp: branch
            .most_recent_commit
            .as_ref()
            .map(|commit| commit.commit_timestamp as u64),
        upstream: branch.upstream.as_ref().map(|upstream| proto::GitUpstream {
            ref_name: upstream.ref_name.to_string(),
            tracking: upstream
                .tracking
                .status()
                .map(|upstream| proto::UpstreamTracking {
                    ahead: upstream.ahead as u64,
                    behind: upstream.behind as u64,
                }),
        }),
        most_recent_commit: branch
            .most_recent_commit
            .as_ref()
            .map(|commit| proto::CommitSummary {
                sha: commit.sha.to_string(),
                subject: commit.subject.to_string(),
                commit_timestamp: commit.commit_timestamp,
                author_name: commit.author_name.to_string(),
            }),
    }
}

fn worktree_to_proto(worktree: &git::repository::Worktree) -> proto::Worktree {
    proto::Worktree {
        path: worktree.path.to_string_lossy().to_string(),
        ref_name: worktree
            .ref_name
            .as_ref()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        sha: worktree.sha.to_string(),
        is_main: worktree.is_main,
        is_bare: worktree.is_bare,
    }
}

fn proto_to_worktree(proto: &proto::Worktree) -> git::repository::Worktree {
    git::repository::Worktree {
        path: PathBuf::from(proto.path.clone()),
        ref_name: if proto.ref_name.is_empty() {
            None
        } else {
            Some(SharedString::from(&proto.ref_name))
        },
        sha: proto.sha.clone().into(),
        is_main: proto.is_main,
        is_bare: proto.is_bare,
    }
}

fn proto_to_branch(proto: &proto::Branch) -> git::repository::Branch {
    git::repository::Branch {
        is_head: proto.is_head,
        ref_name: proto.ref_name.clone().into(),
        upstream: proto
            .upstream
            .as_ref()
            .map(|upstream| git::repository::Upstream {
                ref_name: upstream.ref_name.to_string().into(),
                tracking: upstream
                    .tracking
                    .as_ref()
                    .map(|tracking| {
                        git::repository::UpstreamTracking::Tracked(UpstreamTrackingStatus {
                            ahead: tracking.ahead as u32,
                            behind: tracking.behind as u32,
                        })
                    })
                    .unwrap_or(git::repository::UpstreamTracking::Gone),
            }),
        most_recent_commit: proto.most_recent_commit.as_ref().map(|commit| {
            git::repository::CommitSummary {
                sha: commit.sha.to_string().into(),
                subject: commit.subject.to_string().into(),
                commit_timestamp: commit.commit_timestamp,
                author_name: commit.author_name.to_string().into(),
                has_parent: true,
            }
        }),
    }
}

fn commit_details_to_proto(commit: &CommitDetails) -> proto::GitCommitDetails {
    proto::GitCommitDetails {
        sha: commit.sha.to_string(),
        message: commit.message.to_string(),
        commit_timestamp: commit.commit_timestamp,
        author_email: commit.author_email.to_string(),
        author_name: commit.author_name.to_string(),
    }
}

fn proto_to_commit_details(proto: &proto::GitCommitDetails) -> CommitDetails {
    CommitDetails {
        sha: proto.sha.clone().into(),
        message: proto.message.clone().into(),
        commit_timestamp: proto.commit_timestamp,
        author_email: proto.author_email.clone().into(),
        author_name: proto.author_name.clone().into(),
    }
}

async fn append_pattern_to_ignore_file(
    fs: Arc<dyn Fs>,
    file_path: PathBuf,
    pattern: String,
) -> Result<()> {
    let existing_content = match fs.load(&file_path).await {
        Ok(content) => content,
        Err(error)
            if error
                .root_cause()
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            String::new()
        }
        Err(error) => {
            return Err(error).with_context(|| format!("loading {}", file_path.display()));
        }
    };

    if existing_content.lines().any(|line| line.trim() == pattern) {
        return Ok(());
    }

    let new_content = if existing_content.is_empty() {
        format!("{}\n", pattern)
    } else if existing_content.ends_with('\n') {
        format!("{}{}\n", existing_content, pattern)
    } else {
        format!("{}\n{}\n", existing_content, pattern)
    };

    fs.save(
        &file_path,
        &text::Rope::from(new_content.as_str()),
        text::LineEnding::Unix,
    )
    .await
}

fn git_xdg_config_path(xdg_config_home: Option<OsString>) -> PathBuf {
    xdg_config_home
        .filter(|config_home| !config_home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".config"))
        .join("git")
        .join("config")
}

#[cfg(any(test, feature = "test-support"))]
impl Repository {
    pub fn set_branch_list_for_test(&mut self, branches: Vec<Branch>, cx: &mut Context<Self>) {
        self.snapshot.branch_list = branches.into();
        cx.emit(RepositoryEvent::BranchListChanged);
    }

    pub fn loaded_commit_data_for_test(&self) -> HashMap<Oid, CommitData> {
        self.commit_data
            .iter()
            .filter_map(|(sha, state)| match state {
                CommitDataState::Loaded(data) => Some((*sha, data.as_ref().clone())),
                CommitDataState::Loading(_) => None,
            })
            .collect()
    }
}

fn blame_at_head(
    repo: &Repository,
    repo_path: RepoPath,
    buffer: &Buffer,
    content: Rope,
    cx: &App,
) -> Task<Result<Option<Blame>>> {
    if buffer.encoding() == UTF_8 && !buffer.has_bom() {
        return Task::ready(Ok(None));
    }
    let is_untracked = repo
        .status_for_path(&repo_path)
        .is_some_and(|entry| entry.status.is_untracked());
    let Some(head_sha) = repo
        .head_commit
        .as_ref()
        .map(|commit| commit.sha.clone())
        .filter(|_| !is_untracked)
    else {
        return Task::ready(Ok(None));
    };
    let repository_state = repo.repository_state.clone();

    cx.background_spawn(async move {
        let revision: Oid = head_sha.parse()?;
        let RepositoryState::Local(LocalRepositoryState { backend, .. }) =
            repository_state.await.map_err(|err| anyhow!(err))?
        else {
            return Ok(None);
        };
        let Some(mut head) = backend
            .load_textconv_revision(format!("{revision}:{}", repo_path.as_unix_str()))
            .await
            .ok()
            .and_then(|content| decode_text(content).ok())
        else {
            return Ok(None);
        };
        if [ISO_2022_JP, UTF_16LE, UTF_16BE].contains(&head.encoding) {
            return Ok(None);
        }
        if backend
            .has_filter_or_ident_attribute(repo_path.clone())
            .await
            .log_err()
            .unwrap_or(true)
        {
            return Ok(None);
        }
        if head.text.is_empty() {
            return Ok(Some(Blame::default()));
        }
        text::LineEnding::normalize(&mut head.text);
        let is_unchanged = content.chunks().equals_str(&head.text);

        let Some(blame) = backend
            .blame_at_revision(repo_path.clone(), revision)
            .await
            .with_context(|| format!("Failed to blame {:?}", repo_path.as_ref()))
            .log_err()
        else {
            return Ok(None);
        };
        let buffer_text = (!is_unchanged).then(|| content.to_string());
        let entries =
            map_head_blame_through_diff(blame.entries, &head.text, buffer_text.as_deref());
        Ok(entries.map(|entries| Blame { entries, ..blame }))
    })
}

fn map_head_blame_through_diff(
    head_entries: Vec<git::blame::BlameEntry>,
    head_text: &str,
    buffer_text: Option<&str>,
) -> Option<Vec<git::blame::BlameEntry>> {
    let head_row_count = head_text.split_inclusive('\n').count() as u32;
    if head_entries.iter().map(|entry| entry.range.end).max() != Some(head_row_count) {
        return None;
    }
    let Some(buffer_text) = buffer_text else {
        return Some(head_entries);
    };

    let mut mapped = Vec::new();
    let mut entry_ix = 0;
    let mut head_row = 0;
    let mut buffer_row = 0;
    let mut keep_rows = |head_rows: Range<u32>, buffer_start: u32| {
        while let Some(entry) = head_entries.get(entry_ix) {
            let start = entry.range.start.max(head_rows.start);
            let end = entry.range.end.min(head_rows.end);
            if start < end {
                mapped.push(git::blame::BlameEntry {
                    range: start - head_rows.start + buffer_start
                        ..end - head_rows.start + buffer_start,
                    ..blame_entry_for_rows(entry, start..end)
                });
            }
            if entry.range.end > head_rows.end {
                break;
            }
            entry_ix += 1;
        }
    };
    for (head_rows, buffer_rows) in buffer_diff::changed_row_ranges(head_text, buffer_text) {
        keep_rows(head_row..head_rows.start, buffer_row);
        head_row = head_rows.end;
        buffer_row = buffer_rows.end;
    }
    keep_rows(head_row..head_row_count, buffer_row);
    Some(mapped)
}

fn blame_entry_for_rows(
    entry: &git::blame::BlameEntry,
    rows: Range<u32>,
) -> git::blame::BlameEntry {
    git::blame::BlameEntry {
        original_line_number: entry.original_line_number + (rows.start - entry.range.start),
        range: rows,
        ..entry.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Project;
    use fs::{FakeBlobReadGate, FakeFs, Fs};
    use git::repository::{RepoPath, repo_path};
    use gpui::proptest::prelude::*;
    use gpui::{TestAppContext, UpdateGlobal};
    use rand::{Rng as _, SeedableRng, rngs::StdRng};
    use serde_json::json;
    use settings::SettingsStore;
    use std::path::{Path, PathBuf};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    fn head_blame(ranges: &[(u8, std::ops::Range<u32>)]) -> Vec<git::blame::BlameEntry> {
        ranges
            .iter()
            .map(|(commit, range)| git::blame::BlameEntry {
                sha: Oid::from_bytes(&[*commit; 20]).unwrap(),
                range: range.clone(),
                original_line_number: range.start + 1,
                author: None,
                author_mail: None,
                author_time: None,
                author_tz: None,
                committer_name: None,
                committer_email: None,
                committer_time: None,
                committer_tz: None,
                summary: None,
                previous: None,
                filename: String::new(),
                boundary: false,
            })
            .collect()
    }

    fn map_blame(
        head_text: &str,
        buffer_text: Option<&str>,
        blame: &[(u8, std::ops::Range<u32>)],
    ) -> Option<Vec<(u8, std::ops::Range<u32>)>> {
        map_head_blame_through_diff(head_blame(blame), head_text, buffer_text).map(commit_rows)
    }

    fn commit_rows(entries: Vec<git::blame::BlameEntry>) -> Vec<(u8, std::ops::Range<u32>)> {
        entries
            .into_iter()
            .map(|entry| (entry.sha.as_bytes()[0], entry.range))
            .collect()
    }

    #[test]
    fn test_map_head_blame_through_diff() {
        let head = "a\nb\nc\nd\n";
        let blame = [(1, 0..2), (2, 2..3), (3, 3..4)];

        assert_eq!(
            map_blame(head, None, &blame),
            Some(vec![(1, 0..2), (2, 2..3), (3, 3..4)])
        );
        assert_eq!(
            map_blame(head, Some("a\nB\nc\nd\n"), &blame),
            Some(vec![(1, 0..1), (2, 2..3), (3, 3..4)])
        );
        assert_eq!(
            map_blame(head, Some("a\nb\nx\ny\nc\nd\n"), &blame),
            Some(vec![(1, 0..2), (2, 4..5), (3, 5..6)])
        );
        assert_eq!(
            map_blame(head, Some("a\nd\n"), &blame),
            Some(vec![(1, 0..1), (3, 1..2)])
        );
        assert_eq!(
            map_blame(head, Some("A\nb\nc\nd\n"), &blame),
            Some(vec![(1, 1..2), (2, 2..3), (3, 3..4)])
        );
        assert_eq!(
            map_blame(head, Some("x\na\nb\nc\nd\n"), &blame),
            Some(vec![(1, 1..3), (2, 3..4), (3, 4..5)])
        );
        assert_eq!(
            map_blame(head, Some("a\nb\nc\nD\n"), &blame),
            Some(vec![(1, 0..2), (2, 2..3)])
        );
        assert_eq!(
            map_blame(head, Some("a\nb\nc\n"), &blame),
            Some(vec![(1, 0..2), (2, 2..3)])
        );
        assert_eq!(
            map_blame(head, Some("a\nb\nc\nd\ne\n"), &blame),
            Some(vec![(1, 0..2), (2, 2..3), (3, 3..4)])
        );
        assert_eq!(
            map_blame(head, Some("a\nb\nc\nd"), &blame),
            Some(vec![(1, 0..2), (2, 2..3)])
        );
        assert_eq!(
            map_blame("a\nb\nc\nd", Some(head), &blame),
            Some(vec![(1, 0..2), (2, 2..3)])
        );
        assert_eq!(
            map_blame("a\nb\nc\nd", None, &blame),
            Some(vec![(1, 0..2), (2, 2..3), (3, 3..4)])
        );
        assert_eq!(
            map_blame("a\nb\nc\nd", Some("a\nb\nc\nd\ne"), &blame),
            Some(vec![(1, 0..2), (2, 2..3)])
        );
        assert_eq!(map_blame(head, Some("\n"), &blame), Some(vec![]));
        assert_eq!(map_blame(head, Some(""), &blame), Some(vec![]));
        assert_eq!(
            map_head_blame_through_diff(head_blame(&[(1, 0..4)]), head, Some("b\nX\nd\n"))
                .unwrap()
                .into_iter()
                .map(|entry| (entry.range, entry.original_line_number))
                .collect::<Vec<_>>(),
            [(0..1, 2), (2..3, 4)]
        );

        for buffer_text in [None, Some("a\nB\nc\nd\n")] {
            assert_eq!(map_blame(head, buffer_text, &[(1, 0..5)]), None);
            assert_eq!(map_blame(head, buffer_text, &[(1, 0..3)]), None);
            assert_eq!(map_blame(head, buffer_text, &[]), None);
        }
    }

    #[gpui::test]
    async fn test_conflict_parse_after_status_cleared(cx: &mut TestAppContext) {
        for cancel_task in [false, true] {
            let buffer = cx.new(|cx| {
                Buffer::local("<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n", cx)
            });
            let snapshot = buffer.read_with(cx, |buffer, _| buffer.text_snapshot());
            let conflict_set = cx.new(|cx| ConflictSet::new(snapshot.remote_id(), true, cx));
            let state = cx.new(|cx| BufferGitState::new(WeakEntity::new_invalid(), cx));
            let receiver = state.update(cx, |state, cx| {
                state.conflict_set = Some(conflict_set.downgrade());
                state.reparse_conflict_markers(snapshot.clone(), cx)
            });

            // Clear the status before the queued parse can publish its result.
            conflict_set.update(cx, |conflict_set, cx| {
                conflict_set.set_has_conflict(false, cx);
            });
            if cancel_task {
                let receiver =
                    state.update(cx, |state, cx| state.reparse_conflict_markers(snapshot, cx));
                assert!(receiver.await.is_err());
                state.read_with(cx, |state, _| {
                    assert!(state.reparse_conflict_markers_task.is_none());
                });
            }
            assert_eq!(receiver.await.is_err(), cancel_task);
            conflict_set.read_with(cx, |conflict_set, _| {
                assert!(conflict_set.snapshot.conflicts.is_empty());
            });
        }
    }

    #[gpui::test]
    async fn test_auto_fetch_without_manual_git_operation(cx: &mut TestAppContext) {
        use git::repository::{Upstream, UpstreamTracking};
        use util::path;

        init_test(cx);
        cx.update(|cx| {
            crate::trusted_worktrees::init(Default::default(), cx);
            SettingsStore::update_global(cx, |store, cx| {
                store.set_user_settings(
                    r#"{"session":{"trust_all_worktrees":true},"git":{"auto_fetch":{"enabled":true,"interval_secs":15}}}"#,
                    cx,
                ).expect("valid settings");
            });
        });
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/project"),
            json!({".git": {}, "README.md": "project"}),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new(path!("/project"))], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();
        let fetches = fs
            .with_git_state(Path::new(path!("/project/.git")), false, |state| {
                state.fetches.clone()
            })
            .expect("repository exists");
        assert!(fetches.lock().is_empty());
        cx.executor().advance_clock(Duration::from_secs(15));
        cx.run_until_parked();
        assert!(fetches.lock().is_empty(), "no remotes to fetch");

        for (default_branch, branch, upstream, expected) in [
            (
                Some("refs/remotes/upstream/main"),
                Some("refs/heads/feature"),
                Some("refs/remotes/fork/topic"),
                vec!["fork", "upstream"],
            ),
            (
                Some("refs/remotes/upstream/main"),
                Some("refs/heads/feature"),
                Some("refs/remotes/upstream/topic"),
                vec!["upstream"],
            ),
            (
                Some("refs/remotes/origin/main"),
                Some("refs/heads/feature"),
                Some("refs/remotes/fork/topic"),
                vec!["fork", "origin"],
            ),
            (
                Some("refs/heads/main"),
                Some("refs/heads/feature"),
                Some("refs/remotes/fork/topic"),
                vec!["central", "fork"],
            ),
            (
                Some("refs/heads/release/stable"),
                Some("refs/heads/feature"),
                Some("refs/remotes/central/topic"),
                vec!["central"],
            ),
            (
                Some("refs/heads/untracked"),
                Some("refs/heads/feature"),
                Some("refs/remotes/fork/topic"),
                vec!["fork"],
            ),
            (
                Some("refs/remotes/upstream/main"),
                Some("refs/heads/feature"),
                None,
                vec!["upstream"],
            ),
            (
                Some("refs/remotes/upstream/main"),
                None,
                None,
                vec!["upstream"],
            ),
            (
                None,
                Some("refs/heads/feature"),
                Some("refs/remotes/fork/topic"),
                vec!["fork"],
            ),
            (
                None,
                Some("refs/heads/feature"),
                Some("refs/heads/other"),
                vec![],
            ),
            (None, None, None, vec![]),
        ] {
            fs.with_git_state(Path::new(path!("/project/.git")), true, |state| {
                state.branches = [
                    "refs/heads/main",
                    "refs/heads/release/stable",
                    "refs/heads/untracked",
                    "refs/heads/feature",
                    "refs/remotes/origin/main",
                    "refs/remotes/upstream/main",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect();
                state.default_branch_ref = default_branch.map(str::to_owned);
                state.current_branch_name = branch.map(str::to_owned);
                state.branch_upstreams.clear();
                for (branch, upstream) in [
                    ("refs/heads/main", Some("refs/remotes/central/main")),
                    (
                        "refs/heads/release/stable",
                        Some("refs/remotes/central/stable"),
                    ),
                    ("refs/heads/feature", upstream),
                ] {
                    let Some(upstream) = upstream else {
                        continue;
                    };
                    state.branch_upstreams.insert(
                        branch.into(),
                        Upstream {
                            ref_name: upstream.into(),
                            tracking: UpstreamTracking::Tracked(UpstreamTrackingStatus {
                                ahead: 0,
                                behind: 0,
                            }),
                        },
                    );
                }
                state.remotes = ["origin", "upstream", "central", "fork", "unrelated"]
                    .into_iter()
                    .map(|remote| {
                        (
                            remote.to_owned(),
                            format!("https://example.com/{remote}.git"),
                        )
                    })
                    .collect();
                state.fetches.lock().clear();
            })
            .expect("repository exists");
            project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(15));
            cx.run_until_parked();

            let mut fetched_remotes = fetches
                .lock()
                .iter()
                .map(|options| options.name().to_string())
                .collect::<Vec<_>>();
            fetched_remotes.sort();
            assert_eq!(
                fetched_remotes, expected,
                "default_branch={default_branch:?}, branch={branch:?}, upstream={upstream:?}"
            );
        }
    }

    type TestPasswordPrompt = (
        String,
        oneshot::Sender<EncryptedPassword>,
        oneshot::Receiver<()>,
    );

    fn test_askpass_delegate(
        cx: &mut TestAppContext,
    ) -> (AskPassDelegate, mpsc::UnboundedReceiver<TestPasswordPrompt>) {
        let (prompt_sender, prompt_receiver) = mpsc::unbounded();
        let delegate = AskPassDelegate::new_with_cancellation(
            &mut cx.to_async(),
            move |prompt, response_sender, cancellation, _| {
                prompt_sender
                    .unbounded_send((prompt, response_sender, cancellation))
                    .expect("prompt receiver should remain open");
            },
        );
        (delegate, prompt_receiver)
    }

    #[gpui::test]
    async fn ending_remote_operation_cancels_active_askpass(cx: &mut TestAppContext) {
        let delegates = RemoteAskPassDelegates::default();
        let (delegate, mut prompts) = test_askpass_delegate(cx);
        let operation = RemoteAskPassOperation::new(1, delegate, delegates.clone());
        let password_request = cx.executor().spawn({
            let delegates = delegates.clone();
            async move { request_remote_password(&delegates, 1, "Password:".to_string()).await }
        });
        let (_, response_sender, cancellation) = prompts
            .next()
            .await
            .expect("password prompt should be received");

        drop(operation);

        assert!(cancellation.await.is_err());
        let Err(error) = password_request.await else {
            panic!("password request should be cancelled")
        };
        assert!(error.to_string().contains("remote Git operation ended"));
        assert!(delegates.lock().is_empty());
        drop(response_sender);
    }

    #[gpui::test]
    async fn successful_remote_askpass_allows_another_prompt(cx: &mut TestAppContext) {
        let delegates = RemoteAskPassDelegates::default();
        let (delegate, mut prompts) = test_askpass_delegate(cx);
        let operation = RemoteAskPassOperation::new(1, delegate, delegates.clone());

        for expected_prompt in ["Username:", "Password:"] {
            let password_request =
                cx.executor().spawn({
                    let delegates = delegates.clone();
                    async move {
                        request_remote_password(&delegates, 1, expected_prompt.to_string()).await
                    }
                });
            let (prompt, response_sender, cancellation) = prompts
                .next()
                .await
                .expect("password prompt should be received");
            assert_eq!(prompt, expected_prompt);
            assert!(
                response_sender
                    .send(
                        EncryptedPassword::try_from("secret")
                            .expect("test password should be encryptable")
                    )
                    .is_ok()
            );
            assert!(password_request.await.is_ok());
            assert!(cancellation.await.is_err());
            assert!(
                delegates
                    .lock()
                    .get(&1)
                    .expect("operation should remain registered")
                    .active_request_cancellation
                    .is_none()
            );
        }

        drop(operation);
    }

    #[gpui::test]
    async fn concurrent_remote_askpass_request_is_rejected(cx: &mut TestAppContext) {
        let delegates = RemoteAskPassDelegates::default();
        let (delegate, mut prompts) = test_askpass_delegate(cx);
        let operation = RemoteAskPassOperation::new(1, delegate, delegates.clone());
        let first_request = cx.executor().spawn({
            let delegates = delegates.clone();
            async move { request_remote_password(&delegates, 1, "First:".to_string()).await }
        });
        let (_, response_sender, cancellation) = prompts
            .next()
            .await
            .expect("first password prompt should be received");

        let Err(error) = request_remote_password(&delegates, 1, "Second:".to_string()).await else {
            panic!("concurrent prompt should be rejected");
        };

        assert!(error.to_string().contains("already active"));
        assert!(prompts.next().now_or_never().is_none());

        drop(operation);
        assert!(cancellation.await.is_err());
        assert!(first_request.await.is_err());
        drop(response_sender);
    }

    #[gpui::test]
    async fn remote_askpass_is_rejected_after_operation_ends(cx: &mut TestAppContext) {
        let delegates = RemoteAskPassDelegates::default();
        let (delegate, mut prompts) = test_askpass_delegate(cx);
        let operation = RemoteAskPassOperation::new(1, delegate, delegates.clone());
        drop(operation);

        let Err(error) = request_remote_password(&delegates, 1, "Password:".to_string()).await
        else {
            panic!("prompt should be rejected after operation ends");
        };

        assert!(error.to_string().contains("no longer exists"));
        assert!(prompts.next().now_or_never().is_none());
    }

    #[gpui::test]
    async fn late_remote_askpass_response_does_not_restore_operation(cx: &mut TestAppContext) {
        let delegates = RemoteAskPassDelegates::default();
        let (delegate, mut prompts) = test_askpass_delegate(cx);
        let operation = RemoteAskPassOperation::new(1, delegate, delegates.clone());
        let password_request = cx.executor().spawn({
            let delegates = delegates.clone();
            async move { request_remote_password(&delegates, 1, "Password:".to_string()).await }
        });
        let (_, response_sender, cancellation) = prompts
            .next()
            .await
            .expect("password prompt should be received");

        drop(operation);
        assert!(cancellation.await.is_err());
        assert!(
            response_sender
                .send(
                    EncryptedPassword::try_from("secret")
                        .expect("test password should be encryptable")
                )
                .is_err()
        );
        assert!(password_request.await.is_err());
        assert!(delegates.lock().is_empty());
    }

    #[test]
    fn test_disambiguated_display_names() {
        fn names_in(path_style: PathStyle, paths: &[&str]) -> Vec<String> {
            let paths: Vec<Arc<Path>> = paths
                .iter()
                .map(|path| Arc::from(Path::new(path)))
                .collect();
            disambiguated_display_names(&paths, path_style)
                .into_iter()
                .map(|name| name.to_string())
                .collect()
        }
        fn names(paths: &[&str]) -> Vec<String> {
            names_in(PathStyle::Unix, paths)
        }

        // Distinct leaf names are left alone, however deeply they are nested.
        assert_eq!(
            names(&["/home/me/foo", "/home/me/nested/bar"]),
            vec!["foo", "bar"]
        );

        // Submodules parked under a directory of the same name: only the
        // colliding entries grow a parent component.
        assert_eq!(
            names(&[
                "/work/platform",
                "/work/platform/services/gateway/src",
                "/work/platform/services/panel/src",
            ]),
            vec!["platform", "gateway/src", "panel/src"]
        );

        // One parent is not always enough.
        assert_eq!(
            names(&["/work/a/lib/protos", "/work/b/lib/protos"]),
            vec!["a/lib/protos", "b/lib/protos"]
        );

        // Paths that stay equal all the way up terminate rather than growing
        // forever, and a label never reaches past the first path component.
        assert_eq!(
            names(&["/work/src", "/work/src"]),
            vec!["work/src", "work/src"]
        );

        assert!(names(&[]).is_empty());

        // Windows paths are split and rejoined by the project's own separators,
        // not the host's, so a Windows remote works from a Unix host. The drive
        // letter is a prefix rather than a component a label can grow into.
        assert_eq!(
            names_in(
                PathStyle::Windows,
                &[r"C:\work\a\lib\protos", r"C:\work\b\lib\protos"],
            ),
            vec![r"a\lib\protos", r"b\lib\protos"]
        );
        assert_eq!(
            names_in(PathStyle::Windows, &[r"C:\src", r"C:\src"]),
            vec!["src", "src"]
        );

        // Relative components are not names a label can be built from.
        assert_eq!(names(&["/work/./a/../b"]), vec!["b"]);
    }

    #[test]
    fn test_is_submodule_git_dir() {
        assert!(is_submodule_git_dir(Path::new("/Foo/.git/modules/Bar")));
        assert!(is_submodule_git_dir(Path::new(
            "/Foo/.git/modules/nested/modules/Baz"
        )));
        // Bare superprojects keep their git dir in a `*.git` directory.
        assert!(is_submodule_git_dir(Path::new("/Foo/foo.git/modules/Bar")));

        // Not submodules: a normal repo, a linked worktree, and a bare repo.
        assert!(!is_submodule_git_dir(Path::new("/Foo/Bar/.git")));
        assert!(!is_submodule_git_dir(Path::new(
            "/repo/.git/worktrees/feature"
        )));
        assert!(!is_submodule_git_dir(Path::new("/foo/.bare")));
        // A directory literally named `modules` that isn't under a git dir.
        assert!(!is_submodule_git_dir(Path::new("/Foo/modules/Bar")));
    }

    #[gpui::test]
    async fn test_get_permalink_for_file_without_selection(cx: &mut TestAppContext) {
        use util::rel_path::rel_path;

        init_test(cx);
        cx.update(|cx| {
            GitHostingProviderRegistry::default_global(cx);
            git_hosting_providers::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "src": { "main.rs": "fn main() {}\n" },
            }),
        )
        .await;

        let sha = "e6ebe7974deb6bb6cc0e2595c8ec31f0c71084b7";
        fs.set_head_for_repo(
            Path::new("/project/.git"),
            &[("src/main.rs", "fn main() {}\n".into())],
            sha,
        );
        fs.set_remote_for_repo(
            Path::new("/project/.git"),
            "origin",
            "https://github.com/zed-industries/zed.git",
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let project_path = ProjectPath {
            worktree_id,
            path: rel_path("src/main.rs").into(),
        };

        let permalink = project
            .update(cx, |project, cx| {
                project.get_file_permalink(&project_path, cx)
            })
            .await
            .unwrap();

        assert_eq!(
            permalink.as_str(),
            &format!("https://github.com/zed-industries/zed/blob/{sha}/src/main.rs")
        );
        assert!(permalink.fragment().is_none());
    }

    #[gpui::test]
    async fn test_resolve_git_worktree_to_main_repo_ignores_submodule(cx: &mut TestAppContext) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/Foo"),
            json!({
                ".git": {
                    "modules": {
                        "Bar": {
                            "HEAD": "ref: refs/heads/main"
                        }
                    }
                },
                "Bar": {
                    ".git": "gitdir: ../.git/modules/Bar\n",
                    "src": { "main.rs": "" }
                }
            }),
        )
        .await;

        // A submodule must not resolve to the superproject's `.git/modules/<name>`;
        // it stays at its own working directory (handled by the caller falling back
        // to the raw path).
        let resolved = resolve_git_worktree_to_main_repo(fs.as_ref(), Path::new("/Foo/Bar")).await;
        assert_eq!(resolved, None);
    }

    #[gpui::test]
    fn test_decode_git_text(cx: &mut TestAppContext) {
        let old_text = "строка один\nстрока два\n";
        let new_text = "строка один\nстрока три\n";
        let sparse_nul_text = format!("{}\0", "a".repeat(4096));
        for (encoding, has_bom) in [
            (encoding_rs::WINDOWS_1251, false),
            (encoding_rs::UTF_16LE, false),
            (encoding_rs::UTF_16LE, true),
            (encoding_rs::UTF_16BE, false),
            (encoding_rs::UTF_16BE, true),
        ] {
            let old_bytes = encode_text(old_text.to_owned(), encoding, has_bom);
            let new_bytes = encode_text(new_text.to_owned(), encoding, has_bom);
            let decoded_old = decode_git_text(old_bytes).unwrap();
            let decoded_new = decode_git_text(new_bytes).unwrap();
            assert_eq!(decoded_old, old_text);
            assert_eq!(decoded_new, new_text);
            let buffer = cx.new(|cx| Buffer::local(decoded_new, cx));
            let buffer_snapshot = buffer.read_with(cx, |buffer, _| buffer.snapshot());
            let diff =
                cx.new(|cx| BufferDiff::new_with_base_text(&decoded_old, &buffer_snapshot, cx));
            let diff = diff.update(cx, |diff, cx| diff.snapshot(cx));
            let hunks = diff.hunks(&buffer_snapshot).collect::<Vec<_>>();
            let [hunk] = hunks.as_slice() else {
                panic!("expected one modified hunk, got {hunks:?}");
            };

            assert_eq!(hunk.range, text::Point::new(1, 0)..text::Point::new(2, 0));
            assert_eq!(
                hunk.diff_base_byte_range,
                old_text.find("строка два").unwrap()..old_text.len()
            );
            assert_eq!(
                decode_git_text(encode_text(sparse_nul_text.clone(), encoding, has_bom))
                    .unwrap_err()
                    .to_string(),
                "Binary files are not supported"
            );
        }
    }

    #[gpui::test]
    async fn test_open_uncommitted_diff_skips_symlinks(cx: &mut TestAppContext) {
        use util::rel_path::rel_path;

        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "target.txt": "rule one\nrule two\n",
            }),
        )
        .await;
        fs.insert_symlink("/project/agents.md", PathBuf::from("target.txt"))
            .await;

        fs.set_head_and_index_for_repo(
            Path::new("/project/.git"),
            &[
                // git stores the symlink's target path as the blob for `agents.md`
                ("agents.md", "target.txt".into()),
                ("target.txt", "rule one\n".into()),
            ],
        );

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        // symlink file should not produce a base diff
        let symlink_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("agents.md")), cx)
            })
            .await
            .unwrap();
        let symlink_diff = project
            .update(cx, |project, cx| {
                project.open_uncommitted_diff(symlink_buffer, cx)
            })
            .await
            .unwrap();
        symlink_diff.read_with(cx, |diff, _| {
            assert!(
                !diff.base_text_exists(),
                "symlinked buffer should not have a git diff base"
            );
        });

        // regular file should still produce a base diff
        let regular_buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("target.txt")), cx)
            })
            .await
            .unwrap();
        let regular_diff = project
            .update(cx, |project, cx| {
                project.open_uncommitted_diff(regular_buffer, cx)
            })
            .await
            .unwrap();
        regular_diff.read_with(cx, |diff, _| {
            assert!(
                diff.base_text_exists(),
                "regular file should have a git diff base"
            );
        });
    }

    async fn setup_repository(
        cx: &mut TestAppContext,
        contents_by_path: &[(&str, String)],
    ) -> (Arc<FakeFs>, Entity<Project>, Entity<Repository>) {
        use util::path;

        let project_root = Path::new(path!("/project"));
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(project_root, json!({ ".git": {} })).await;
        fs.set_head_and_index_for_repo(&project_root.join(".git"), contents_by_path);
        let project = Project::test(fs.clone(), [project_root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let repository =
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
        (fs, project, repository)
    }

    #[gpui::test]
    async fn test_diff_base_loads_fail_when_their_job_is_dropped(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, repository) = setup_repository(cx, &[]).await;

        let load_both = |repository: &mut Repository, cx: &mut Context<Repository>| {
            let buffer_id = BufferId::new(1).unwrap();
            (
                repository.load_committed_text(buffer_id, repo_path("a.txt"), cx),
                repository.load_staged_text(buffer_id, repo_path("a.txt"), cx),
            )
        };
        let queued_loads = repository.update(cx, |repository, cx| {
            let loads = load_both(repository, cx);
            // Cancels the worker. Running the executor then drops its queued job and its end of
            // the job channel.
            repository._worker_task = Task::ready(());
            loads
        });
        cx.run_until_parked();
        let unsent_loads = repository.update(cx, load_both);
        cx.run_until_parked();
        for (committed, staged) in [queued_loads, unsent_loads] {
            assert!(committed.now_or_never().expect("load hung").is_err());
            assert!(staged.now_or_never().expect("load hung").is_err());
        }
    }

    #[gpui::test]
    async fn test_diff_base_loads_join_only_the_newest_queued_job(cx: &mut TestAppContext) {
        init_test(cx);
        let (_, _, repository) = setup_repository(cx, &[("a.txt", "old\n".into())]).await;

        let ((committed, staged), index_write, staged_after_write) =
            repository.update(cx, |repository, cx| {
                let buffer_id = BufferId::new(1).unwrap();
                let first_job_id = repository.job_id;
                let batched_loads = (
                    repository.load_committed_text(buffer_id, repo_path("a.txt"), cx),
                    repository.load_staged_text(buffer_id, repo_path("a.txt"), cx),
                );
                assert_eq!(repository.job_id, first_job_id + 1);
                let index_write = repository.spawn_set_index_text_job(
                    repo_path("a.txt"),
                    Some("new\n".into()),
                    encoding_rs::UTF_8,
                    false,
                    None,
                    cx,
                );
                let staged_after_write =
                    repository.load_staged_text(buffer_id, repo_path("a.txt"), cx);
                assert_eq!(repository.job_id, first_job_id + 3);
                (batched_loads, index_write, staged_after_write)
            });
        assert!(matches!(
            committed.await.unwrap(),
            DiffBasesChange::SetBoth(Some(text)) if text == "old\n"
        ));
        assert_eq!(staged.await.unwrap().as_deref(), Some("old\n"));
        index_write.await.unwrap().unwrap();
        assert_eq!(staged_after_write.await.unwrap().as_deref(), Some("new\n"));
    }

    #[gpui::test]
    async fn test_diff_base_load_with_unreadable_revision_fails_alone(cx: &mut TestAppContext) {
        init_test(cx);
        let paths = ["a.txt", "b.txt", "c.txt"];
        let (fs, _, repository) =
            setup_repository(cx, &paths.map(|path| (path, format!("{path}\n")))).await;
        fs.with_git_state(Path::new(util::path!("/project/.git")), false, |state| {
            state
                .simulated_unreadable_revisions
                .insert("HEAD:b.txt".into());
        })
        .unwrap();

        let ([committed_a, committed_b, committed_c], staged_b) =
            repository.update(cx, |repository, cx| {
                let buffer_id = BufferId::new(1).unwrap();
                (
                    paths
                        .map(|path| repository.load_committed_text(buffer_id, repo_path(path), cx)),
                    repository.load_staged_text(buffer_id, repo_path("b.txt"), cx),
                )
            });
        assert!(matches!(
            committed_a.await.unwrap(),
            DiffBasesChange::SetBoth(Some(text)) if text == "a.txt\n"
        ));
        assert!(committed_b.await.is_err());
        assert!(matches!(
            committed_c.await.unwrap(),
            DiffBasesChange::SetBoth(Some(text)) if text == "c.txt\n"
        ));
        assert_eq!(staged_b.await.unwrap().as_deref(), Some("b.txt\n"));
    }

    #[gpui::test]
    async fn test_diff_base_load_with_newline_in_path_loads_separately(cx: &mut TestAppContext) {
        init_test(cx);
        let paths = ["a.txt", "new\nline.txt", "c.txt"];
        let (fs, _, repository) =
            setup_repository(cx, &paths.map(|path| (path, format!("{path}\n")))).await;
        let dot_git = Path::new(util::path!("/project/.git"));
        cx.run_until_parked();
        fs.with_git_state(dot_git, false, |state| state.load_revisions_calls.clear())
            .unwrap();

        let [committed_a, committed_newline, committed_c] =
            repository.update(cx, |repository, cx| {
                let buffer_id = BufferId::new(1).unwrap();
                paths.map(|path| repository.load_committed_text(buffer_id, repo_path(path), cx))
            });
        assert!(matches!(
            committed_a.await.unwrap(),
            DiffBasesChange::SetBoth(Some(text)) if text == "a.txt\n"
        ));
        assert!(committed_newline.await.is_err());
        assert!(matches!(
            committed_c.await.unwrap(),
            DiffBasesChange::SetBoth(Some(text)) if text == "c.txt\n"
        ));
        let calls = fs
            .with_git_state(dot_git, false, |state| {
                mem::take(&mut state.load_revisions_calls)
            })
            .unwrap();
        assert_eq!(
            calls,
            [
                vec!["HEAD:a.txt", ":a.txt", "HEAD:c.txt", ":c.txt"],
                vec!["HEAD:new\nline.txt", ":new\nline.txt"],
            ]
        );
    }

    #[gpui::test]
    async fn test_diff_base_load_after_worker_respawn_starts_a_new_job(cx: &mut TestAppContext) {
        init_test(cx);
        let (fs, project, repository) = setup_repository(cx, &[("a.txt", "a\n".into())]).await;
        let environment = project.read_with(cx, |project, _| project.environment().downgrade());

        let (canceled_load, load) = repository.update(cx, |repository, cx| {
            let buffer_id = BufferId::new(1).unwrap();
            let canceled_load = repository.load_staged_text(buffer_id, repo_path("a.txt"), cx);
            repository.respawn_local_worker(environment, fs, true, cx);
            let load = repository.load_staged_text(buffer_id, repo_path("a.txt"), cx);
            (canceled_load, load)
        });
        assert!(canceled_load.await.is_err());
        assert_eq!(load.await.unwrap().as_deref(), Some("a\n"));
    }

    #[gpui::test]
    async fn test_diff_base_reload_with_unreadable_revision_fails_alone(cx: &mut TestAppContext) {
        use util::path;

        init_test(cx);
        let project_root = Path::new(path!("/project"));
        let dot_git = project_root.join(".git");
        let names = ["a.txt", "b.txt", "c.txt"];
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            project_root,
            json!({ ".git": {}, "a.txt": "a\n", "b.txt": "b\n", "c.txt": "c\n" }),
        )
        .await;
        fs.set_head_and_index_for_repo(&dot_git, &names.map(|name| (name, format!("old {name}"))));
        let project = Project::test(fs.clone(), [project_root], cx).await;
        let mut buffers_and_diffs = Vec::new();
        for name in names {
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_local_buffer(project_root.join(name), cx)
                })
                .await
                .unwrap();
            let diff = project
                .update(cx, |project, cx| {
                    project.open_uncommitted_diff(buffer.clone(), cx)
                })
                .await
                .unwrap();
            buffers_and_diffs.push((buffer, diff));
        }

        fs.with_git_state(&dot_git, false, |state| {
            state
                .simulated_unreadable_revisions
                .insert("HEAD:b.txt".into());
        })
        .unwrap();
        fs.set_head_and_index_for_repo(&dot_git, &names.map(|name| (name, format!("new {name}"))));
        cx.run_until_parked();

        let base_texts = buffers_and_diffs
            .iter()
            .map(|(_, diff)| diff.read_with(cx, |diff, cx| diff.base_text_string(cx)))
            .collect::<Vec<_>>();
        assert_eq!(
            base_texts,
            [
                Some("new a.txt".into()),
                Some("old b.txt".into()),
                Some("new c.txt".into()),
            ]
        );
    }

    #[gpui::test]
    async fn test_merge_base_list_announces_a_repeated_reload_failure_once(
        cx: &mut TestAppContext,
    ) {
        use diff_buffer_list::{BranchDiffEvent, DiffBase, DiffBufferList};
        use std::{cell::Cell, rc::Rc};
        use util::path;

        init_test(cx);

        let project_root = Path::new(path!("/project"));
        let dot_git = project_root.join(".git");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(project_root, json!({ ".git": {}, "file.txt": "head\n" }))
            .await;
        fs.set_head_and_index_for_repo(&dot_git, &[("file.txt", "head\n".into())]);
        // A merge base blob that can't be read makes every tree diff fail.
        fs.with_git_state(&dot_git, false, |state| {
            state
                .merge_base_contents
                .insert(repo_path("file.txt"), Oid::from_bytes(&[1; 20]).unwrap());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [project_root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        let list = cx.new(|cx| {
            DiffBufferList::new(
                DiffBase::Merge {
                    base_ref: "origin/main".into(),
                },
                git_store,
                None,
                cx,
            )
        });
        let file_list_changes = Rc::new(Cell::new(0));
        cx.update(|cx| {
            let file_list_changes = file_list_changes.clone();
            cx.subscribe(&list, move |_, event, _| {
                if matches!(event, BranchDiffEvent::FileListChanged) {
                    file_list_changes.set(file_list_changes.get() + 1);
                }
            })
            .detach();
        });
        cx.run_until_parked();
        list.read_with(cx, |list, _| assert!(list.tree_diff_error().is_some()));
        assert_eq!(file_list_changes.get(), 1);

        for index_contents in ["staged\n", "head\n"] {
            fs.set_index_for_repo(&dot_git, &[("file.txt", index_contents.into())]);
            cx.run_until_parked();
        }
        list.read_with(cx, |list, _| assert!(list.tree_diff_error().is_some()));
        assert_eq!(
            file_list_changes.get(),
            1,
            "reloads that fail the same way again must not announce a new file list"
        );
    }

    #[gpui::test]
    async fn test_merge_base_status_uses_worktree_contents(cx: &mut TestAppContext) {
        use util::{path, rel_path::rel_path};

        init_test(cx);

        let project_root = Path::new(path!("/project"));
        let dot_git = project_root.join(".git");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            project_root,
            json!({
                ".git": {},
                "committed.txt": "base\n",
            }),
        )
        .await;
        fs.set_head_and_index_for_repo(&dot_git, &[("committed.txt", "head\n".into())]);
        fs.set_merge_base_content_for_repo(&dot_git, &[("committed.txt", "base\n".into())]);

        let project = Project::test(fs.clone(), [project_root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });
        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        let project_path = (worktree_id, rel_path("committed.txt")).into();
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer((worktree_id, rel_path("committed.txt")), cx)
            })
            .await
            .unwrap();
        let buffer_id = buffer.read_with(cx, |buffer, _| buffer.remote_id());

        git_store.read_with(cx, |git_store, cx| {
            assert!(
                git_store
                    .project_path_git_status(&project_path, cx)
                    .is_some_and(|status| status.has_changes())
            );
        });
        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().diff_base =
                        Some(settings::GitDiffBaseSetting::DefaultBranch);
                });
            });
        });
        cx.run_until_parked();

        let display_diff = git_store
            .update(cx, |git_store, cx| {
                git_store.open_display_diff(buffer.clone(), cx)
            })
            .await
            .unwrap();
        display_diff.read_with(cx, |diff, cx| {
            assert_eq!(diff.base_text_string(cx).as_deref(), Some("base\n"));
        });
        git_store.read_with(cx, |git_store, cx| {
            assert_eq!(git_store.display_status_for_buffer_id(buffer_id, cx), None);
            assert_eq!(
                git_store.display_status_for_project_path(&project_path, cx),
                None
            );

            let raw_snapshot = git_store.repo_snapshots(cx).into_values().next().unwrap();
            let display_snapshot = git_store
                .display_repo_snapshots(cx)
                .into_values()
                .next()
                .unwrap();
            assert_eq!(
                raw_snapshot
                    .statuses_by_path
                    .iter()
                    .map(|entry| entry.repo_path.clone())
                    .collect::<Vec<_>>(),
                vec![repo_path("committed.txt")]
            );
            assert_eq!(display_snapshot.statuses_by_path.iter().count(), 0);
        });

        fs.set_merge_base_content_for_repo(&dot_git, &[("committed.txt", "head\n".into())]);
        let repository =
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
        let branches = repository.read_with(cx, |repository, _| {
            repository.snapshot().branch_list.to_vec()
        });
        repository.update(cx, |repository, cx| {
            repository.set_branch_list_for_test(branches, cx)
        });
        cx.run_until_parked();

        git_store.read_with(cx, |git_store, cx| {
            assert!(
                git_store
                    .display_status_for_buffer_id(buffer_id, cx)
                    .is_some_and(|status| status.has_changes())
            );
        });

        let repository_id = repository.read_with(cx, |repository, _| repository.id);
        let display_diff_list = git_store
            .read_with(cx, |git_store, _| {
                git_store.display_diff_for_repo(repository_id)
            })
            .unwrap();
        let weak_display_diff_list = display_diff_list.downgrade();
        drop(display_diff_list);
        drop(display_diff);
        cx.update(|cx| {
            SettingsStore::update_global(cx, |settings, cx| {
                settings.update_user_settings(cx, |settings| {
                    settings.git.get_or_insert_default().diff_base =
                        Some(settings::GitDiffBaseSetting::Head);
                });
            });
        });
        cx.run_until_parked();

        git_store.read_with(cx, |git_store, _| {
            assert!(git_store.display_diff_for_repo(repository_id).is_none());
        });
        assert!(weak_display_diff_list.upgrade().is_none());
    }

    async fn setup_gated_blob_reads(
        cx: &mut TestAppContext,
        count: usize,
    ) -> (FakeBlobReadGate, Entity<Repository>, Vec<git::Oid>) {
        use util::path;

        let project_root = Path::new(path!("/project"));
        let dot_git = project_root.join(".git");
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(project_root, json!({ ".git": {} })).await;

        let entries = (0..count)
            .map(|index| (format!("f{index:02}.txt"), format!("blob-{index:02}\n")))
            .collect::<Vec<_>>();
        let entry_refs = entries
            .iter()
            .map(|(name, content)| (name.as_str(), content.clone()))
            .collect::<Vec<_>>();
        let oids = fs.set_merge_base_content_for_repo(&dot_git, &entry_refs);
        let gate = fs.install_blob_read_gate_for_repo(&dot_git);

        let project = Project::test(fs, [project_root], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let repository =
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
        (gate, repository, oids)
    }

    #[gpui::test]
    async fn test_open_diff_since_after_buffer_edit(cx: &mut TestAppContext) {
        init_test(cx);
        for (has_base, fail_index_write) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let fs = FakeFs::new(cx.executor());
            fs.insert_tree(
                util::path!("/project"),
                json!({ ".git": {}, "file.txt": "old\n" }),
            )
            .await;
            let oids = fs.set_merge_base_content_for_repo(
                util::path!("/project/.git").as_ref(),
                &[("file.txt", "old\n".to_owned())],
            );
            let oid = *oids.first().expect("base blob");
            let gate = fs.install_blob_read_gate_for_repo(util::path!("/project/.git").as_ref());
            let project = Project::test(fs.clone(), [util::path!("/project").as_ref()], cx).await;
            project
                .update(cx, |project, cx| project.git_scans_complete(cx))
                .await;
            let repository = project.read_with(cx, |project, cx| {
                project.active_repository(cx).expect("repository")
            });
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_local_buffer(util::path!("/project/file.txt"), cx)
                })
                .await
                .expect("open buffer");
            let git_store = project.read_with(cx, |project, _| project.git_store().clone());
            let _staged_diff = if fail_index_write {
                fs.with_git_state(util::path!("/project/.git").as_ref(), false, |state| {
                    state.simulated_index_write_error_message =
                        Some("index write failed".to_owned());
                })
                .expect("configure index write failure");
                Some(
                    git_store
                        .update(cx, |git_store, cx| {
                            git_store.open_staged_diff(buffer.clone(), cx)
                        })
                        .await
                        .expect("open staged diff"),
                )
            } else {
                None
            };
            let (index_error_sender, index_error_receiver) = std::sync::mpsc::channel();
            let _subscription = cx.update(|cx| {
                cx.subscribe(&git_store, move |_, event, _| {
                    if let GitStoreEvent::IndexWriteError(error) = event {
                        index_error_sender
                            .send(error.to_string())
                            .expect("record index error");
                    }
                })
            });
            let (release_sender, release_receiver) = oneshot::channel::<()>();
            let held_job = repository.update(cx, |repository, _| {
                repository.send_job("hold", None, move |_, _| async move {
                    release_receiver.await.expect("release job queue");
                })
            });
            let mut diff_task = git_store.update(cx, |git_store, cx| {
                git_store.open_diff_since(has_base.then_some(oid), buffer.clone(), repository, cx)
            });
            cx.run_until_parked();
            assert_eq!(gate.waiting(), usize::from(has_base));
            buffer.update(cx, |buffer, cx| {
                buffer.set_text("new\nextra\n", cx);
            });
            cx.run_until_parked();
            gate.open();
            cx.run_until_parked();
            assert!((&mut diff_task).now_or_never().is_none());
            buffer.update(cx, |buffer, cx| {
                buffer.set_text("latest\nextra\nthird\n", cx);
            });
            cx.run_until_parked();
            if fail_index_write {
                git_store.update(cx, |git_store, cx| {
                    git_store
                        .write_index_text_for_buffer_id(
                            buffer.read(cx).remote_id(),
                            Some("latest\nextra\nthird\n".to_owned()),
                            RequestedIndexEdits {
                                edits: Some(Vec::new()),
                                cancelled: Vec::new(),
                            },
                            cx,
                        )
                        .detach();
                });
            }
            release_sender.send(()).expect("release job queue");
            held_job.await.expect("held job");
            let diff = diff_task.await.expect("open diff");
            diff.read_with(cx, |diff, cx| {
                assert_eq!(diff.changed_row_counts(), (3, u32::from(has_base)));
                assert_eq!(
                    diff.snapshot(cx).buffer_version(),
                    &buffer.read(cx).version()
                );
            });
            cx.run_until_parked();
            if fail_index_write {
                assert_eq!(
                    index_error_receiver.try_recv().expect("index write failed"),
                    "index write failed",
                );
            }
        }
    }

    #[gpui::test]
    async fn test_open_diff_since_retries_after_failed_load(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            util::path!("/project"),
            json!({ ".git": {}, "file.txt": "new\n" }),
        )
        .await;
        let dot_git = Path::new(util::path!("/project/.git"));
        let project = Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        let repository = project.read_with(cx, |project, cx| {
            project.active_repository(cx).expect("repository")
        });
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer(util::path!("/project/file.txt"), cx)
            })
            .await
            .expect("open buffer");
        let git_store = project.read_with(cx, |project, _| project.git_store().clone());
        let oid = git::Oid::from_bytes(&[1; 20]).expect("valid oid");

        let error = git_store
            .update(cx, |git_store, cx| {
                git_store.open_diff_since(Some(oid), buffer.clone(), repository.clone(), cx)
            })
            .await
            .expect_err("blob is missing");
        assert_eq!(error.to_string(), "oid does not exist");

        fs.with_git_state(dot_git, false, |state| {
            state.oids.insert(oid, b"old\n".to_vec());
        })
        .expect("repository exists");
        let diff = git_store
            .update(cx, |git_store, cx| {
                git_store.open_diff_since(Some(oid), buffer.clone(), repository, cx)
            })
            .await
            .expect("retry loads the blob");
        diff.read_with(cx, |diff, cx| {
            assert_eq!(diff.base_text_string(cx).as_deref(), Some("old\n"));
        });
    }

    #[gpui::test]
    async fn test_blob_reads_are_bounded(cx: &mut TestAppContext) {
        init_test(cx);
        let (gate, repository, oids) =
            setup_gated_blob_reads(cx, MAX_CONCURRENT_OBJECT_READS + 4).await;

        let reads = oids
            .iter()
            .map(|oid| {
                repository.update(cx, |repository, cx| repository.load_blob_content(*oid, cx))
            })
            .collect::<Vec<_>>();
        cx.run_until_parked();

        assert_eq!(gate.peak_concurrent(), MAX_CONCURRENT_OBJECT_READS);
        assert_eq!(gate.waiting(), MAX_CONCURRENT_OBJECT_READS);

        gate.open();
        cx.run_until_parked();
        for read in reads {
            read.await.unwrap();
        }
    }

    #[gpui::test]
    async fn test_cancelled_blob_read_releases_permit(cx: &mut TestAppContext) {
        init_test(cx);
        let (gate, repository, oids) =
            setup_gated_blob_reads(cx, MAX_CONCURRENT_OBJECT_READS + 1).await;

        let mut holding = oids[..MAX_CONCURRENT_OBJECT_READS]
            .iter()
            .map(|oid| {
                repository.update(cx, |repository, cx| repository.load_blob_content(*oid, cx))
            })
            .collect::<Vec<_>>();
        cx.run_until_parked();
        assert_eq!(gate.waiting(), MAX_CONCURRENT_OBJECT_READS);

        // One more read can't get a permit, so it never reaches the backend.
        let blocked_oid = oids[MAX_CONCURRENT_OBJECT_READS];
        let _blocked = repository.update(cx, |repository, cx| {
            repository.load_blob_content(blocked_oid, cx)
        });
        cx.run_until_parked();
        assert!(!gate.is_waiting(blocked_oid));

        let cancelled_oid = oids[0];
        drop(holding.remove(0));
        cx.run_until_parked();
        assert!(gate.is_waiting(blocked_oid));
        assert!(!gate.is_waiting(cancelled_oid));
        assert_eq!(gate.waiting(), MAX_CONCURRENT_OBJECT_READS);
        assert_eq!(gate.peak_concurrent(), MAX_CONCURRENT_OBJECT_READS);

        gate.open();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_commit_reads_do_not_wait_on_job_queue(cx: &mut TestAppContext) {
        init_test(cx);
        let (_gate, repository, oids) = setup_gated_blob_reads(cx, 1).await;
        let sha = oids[0].to_string();

        // Hold the serial job queue the way an in-flight fetch does.
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let held = repository.update(cx, |repository, _| {
            repository.send_job("hold", None, move |_, _| async move {
                release_rx.await.ok();
            })
        });

        let details =
            repository.update(cx, |repository, cx| repository.show_commit(sha.clone(), cx));
        let diff = repository.update(cx, |repository, cx| {
            repository.load_commit_diff(sha.clone(), false, cx)
        });
        let mut by_ref = repository.update(cx, |repository, _| repository.show(sha.clone()));
        cx.run_until_parked();

        let details = details
            .now_or_never()
            .expect("show_commit waited on the job queue")
            .unwrap();
        assert_eq!(details.sha.as_ref(), sha);
        diff.now_or_never()
            .expect("load_commit_diff waited on the job queue")
            .unwrap();
        assert!(
            (&mut by_ref).now_or_never().is_none(),
            "show skipped the job queue"
        );

        release_tx.send(()).ok();
        held.await.unwrap();
        cx.run_until_parked();
        assert_eq!(by_ref.await.unwrap().unwrap().sha.as_ref(), sha);
    }

    #[gpui::test]
    async fn test_commit_reads_share_object_read_limit(cx: &mut TestAppContext) {
        init_test(cx);
        let (gate, repository, oids) =
            setup_gated_blob_reads(cx, MAX_CONCURRENT_OBJECT_READS).await;
        let sha = oids[0].to_string();

        let _holding = oids
            .iter()
            .map(|oid| {
                repository.update(cx, |repository, cx| repository.load_blob_content(*oid, cx))
            })
            .collect::<Vec<_>>();
        cx.run_until_parked();
        assert_eq!(gate.waiting(), MAX_CONCURRENT_OBJECT_READS);

        let mut details =
            repository.update(cx, |repository, cx| repository.show_commit(sha.clone(), cx));
        let mut diff = repository.update(cx, |repository, cx| {
            repository.load_commit_diff(sha, false, cx)
        });
        cx.run_until_parked();
        assert!(
            (&mut details).now_or_never().is_none(),
            "show_commit skipped the object read limit"
        );
        assert!(
            (&mut diff).now_or_never().is_none(),
            "load_commit_diff skipped the object read limit"
        );

        gate.release(oids[0]);
        cx.run_until_parked();
        details.await.unwrap();
        diff.await.unwrap();

        gate.open();
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn test_append_pattern_to_ignore_file_creates_and_deduplicates(cx: &mut TestAppContext) {
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let path = PathBuf::from("/root/.gitignore");

        // Appending to a non-existent file creates it with a trailing newline.
        super::append_pattern_to_ignore_file(fs.clone(), path.clone(), "build/".to_string())
            .await
            .unwrap();
        assert_eq!(fs.load(&path).await.unwrap(), "build/\n");

        // Appending the same pattern again is a no-op (deduplication).
        super::append_pattern_to_ignore_file(fs.clone(), path.clone(), "build/".to_string())
            .await
            .unwrap();
        assert_eq!(fs.load(&path).await.unwrap(), "build/\n");

        // Appending a distinct pattern adds it with a trailing newline.
        super::append_pattern_to_ignore_file(fs.clone(), path.clone(), "target/".to_string())
            .await
            .unwrap();
        assert_eq!(fs.load(&path).await.unwrap(), "build/\ntarget/\n");
    }

    #[gpui::test]
    async fn test_append_pattern_adds_newline_before_pattern_when_missing(cx: &mut TestAppContext) {
        let fs: Arc<dyn Fs> = FakeFs::new(cx.executor());
        let path = PathBuf::from("/root/.gitignore");

        // Pre-populate the file without a trailing newline.
        fs.save(&path, &text::Rope::from("*.log"), text::LineEnding::Unix)
            .await
            .unwrap();

        // The new pattern must be written on its own line.
        super::append_pattern_to_ignore_file(fs.clone(), path.clone(), "build/".to_string())
            .await
            .unwrap();
        assert_eq!(fs.load(&path).await.unwrap(), "*.log\nbuild/\n");
    }

    #[test]
    fn test_new_worktree_path_uses_posix_style_for_remote_paths() {
        let work_dir = Path::new("/home/user/dev/lsp-tests");
        let directory =
            worktrees_directory_for_repo(work_dir, "../worktrees", PathStyle::Unix).unwrap();
        let directory = PathStyle::Unix.join(&directory, "nimble-sky");
        let path = PathStyle::Unix.join(&directory, "lsp-tests");

        assert_eq!(
            path,
            PathBuf::from("/home/user/dev/worktrees/lsp-tests/nimble-sky/lsp-tests")
        );
    }

    #[test]
    fn test_new_worktree_path_uses_windows_style_for_remote_paths_on_unix_host() {
        let snapshot = RepositorySnapshot::empty(
            RepositoryId(0),
            Path::new(r"C:\Users\user\dev\lsp-tests").into(),
            None,
            None,
            None,
            PathStyle::Windows,
        );
        let path = snapshot
            .path_for_new_linked_worktree("nimble-sky", "../worktrees")
            .unwrap();
        assert_eq!(
            path,
            PathBuf::from(r"C:\Users\user\dev\worktrees\lsp-tests\nimble-sky\lsp-tests")
        );
    }

    #[test]
    fn test_new_worktree_path_from_windows_remote_linked_worktree_on_unix_host() {
        let snapshot = RepositorySnapshot::empty(
            RepositoryId(0),
            Path::new(r"C:\Users\user\dev\worktrees\lsp-tests\existing-worktree\lsp-tests").into(),
            Some(Path::new(r"C:\Users\user\dev\lsp-tests\.git\worktrees\existing-worktree").into()),
            Some(
                Path::new(
                    r"C:\Users\user\dev\worktrees\lsp-tests\existing-worktree\lsp-tests\.git",
                )
                .into(),
            ),
            Some(Path::new(r"C:\Users\user\dev\lsp-tests\.git").into()),
            PathStyle::Windows,
        );

        assert_eq!(
            snapshot.main_worktree_abs_path(),
            Some(Path::new(r"C:\Users\user\dev\lsp-tests"))
        );
        assert_eq!(
            snapshot
                .path_for_new_linked_worktree("nimble-sky", "../worktrees")
                .unwrap(),
            PathBuf::from(r"C:\Users\user\dev\worktrees\lsp-tests\nimble-sky\lsp-tests")
        );
    }

    #[test]
    fn test_new_worktree_path_rejects_names_outside_worktree_directory() {
        let unix_snapshot = RepositorySnapshot::empty(
            RepositoryId(0),
            Path::new("/home/user/dev/lsp-tests").into(),
            None,
            None,
            None,
            PathStyle::Unix,
        );

        let windows_snapshot = RepositorySnapshot::empty(
            RepositoryId(0),
            Path::new(r"C:\Users\user\dev\lsp-tests").into(),
            None,
            None,
            None,
            PathStyle::Windows,
        );

        for (snapshot, worktree_name) in [
            (&unix_snapshot, ".."),
            (&unix_snapshot, "../.."),
            (&unix_snapshot, "../../test_worktree"),
            (&unix_snapshot, "feature/../../escaped"),
            (&windows_snapshot, "D:trial"),
            (&windows_snapshot, "C:trial"),
        ] {
            assert!(
                snapshot
                    .path_for_new_linked_worktree(worktree_name, "../worktrees")
                    .is_err(),
                "{worktree_name:?} should be rejected"
            );
        }

        // Nested names remain valid as long as they resolve inside the directory.
        assert_eq!(
            unix_snapshot
                .path_for_new_linked_worktree("feature/nested", "../worktrees")
                .unwrap(),
            PathBuf::from("/home/user/dev/worktrees/lsp-tests/feature/nested/lsp-tests")
        );
    }

    #[test]
    fn test_linked_worktree_anchor_path() {
        let cases = [
            // Normal clone (`.git`): the main worktree's checkout is the anchor.
            (
                "/worktrees/zed/feature/zed",
                "/repos/zed/.git/worktrees/feature",
                "/worktrees/zed/feature/zed/.git",
                "/repos/zed/.git",
                PathStyle::Unix,
                Some("/repos/zed"),
                "/repos/zed",
            ),
            (
                r"C:\worktrees\zed\feature\zed",
                r"C:\repos\zed\.git\worktrees\feature",
                r"C:\worktrees\zed\feature\zed\.git",
                r"C:\repos\zed\.git",
                PathStyle::Windows,
                Some(r"C:\repos\zed"),
                r"C:\repos\zed",
            ),
            // Bare clone stored in `.bare`: there is no main worktree, so the parent
            // of `.bare` is the anchor.
            (
                "/worktrees/zed/plum-warbler/zed",
                "/repos/zed/.bare/worktrees/plum-warbler",
                "/worktrees/zed/plum-warbler/zed/.git",
                "/repos/zed/.bare",
                PathStyle::Unix,
                None,
                "/repos/zed",
            ),
            (
                r"C:\worktrees\zed\plum-warbler\zed",
                r"C:\repos\zed\.bare\worktrees\plum-warbler",
                r"C:\worktrees\zed\plum-warbler\zed\.git",
                r"C:\repos\zed\.bare",
                PathStyle::Windows,
                None,
                r"C:\repos\zed",
            ),
            // Bare clone named `repo.git`: there is no main worktree and no parent to
            // strip, so the common directory itself is the anchor.
            (
                "/worktrees/zed.git/plum-warbler/zed.git",
                "/repos/zed.git/worktrees/plum-warbler",
                "/worktrees/zed.git/plum-warbler/zed.git/.git",
                "/repos/zed.git",
                PathStyle::Unix,
                None,
                "/repos/zed.git",
            ),
            (
                r"C:\worktrees\zed.git\plum-warbler\zed.git",
                r"C:\repos\zed.git\worktrees\plum-warbler",
                r"C:\worktrees\zed.git\plum-warbler\zed.git\.git",
                r"C:\repos\zed.git",
                PathStyle::Windows,
                None,
                r"C:\repos\zed.git",
            ),
        ];

        for (
            work_directory,
            repository_dir,
            dot_git,
            common_dir,
            path_style,
            expected_main_worktree,
            expected_anchor,
        ) in cases
        {
            let snapshot = RepositorySnapshot::empty(
                RepositoryId(0),
                Path::new(work_directory).into(),
                Some(Path::new(repository_dir).into()),
                Some(Path::new(dot_git).into()),
                Some(Path::new(common_dir).into()),
                path_style,
            );

            assert_eq!(
                snapshot.main_worktree_abs_path(),
                expected_main_worktree.map(Path::new),
                "main worktree for {work_directory:?} with {path_style:?}",
            );
            assert_eq!(
                snapshot.linked_worktree_anchor_path(),
                Path::new(expected_anchor),
                "anchor for {work_directory:?} with {path_style:?}",
            );
        }
    }

    fn verify_invariants(repository: &Repository) -> anyhow::Result<()> {
        match &repository.commit_data_handler {
            CommitDataHandlerState::Open(handler) => {
                verify_loading_entries_are_pending(repository, handler)?;
                verify_await_result_loading_entries_have_completion_senders(repository, handler)?;
                verify_pending_requests_are_loading(repository, handler)?;
                verify_completion_senders_are_await_result_loading(repository, handler)?;
                verify_completion_senders_are_pending(handler)?;
                verify_non_await_result_loading_entries_have_no_completion_sender(
                    repository, handler,
                )?;
                verify_loaded_entries_are_not_pending(repository, handler)?;
                verify_loaded_entries_have_no_completion_sender(repository, handler)?;
            }
            CommitDataHandlerState::Closed => {
                verify_closed_handler_invariants(repository)?;
            }
        }

        Ok(())
    }

    fn verify_loading_entries_are_pending(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            if matches!(state, CommitDataState::Loading(_)) {
                anyhow::ensure!(
                    handler.pending_requests.contains(sha),
                    "loading commit data for {sha} must be tracked in pending_requests"
                );
            }
        }

        Ok(())
    }

    fn verify_await_result_loading_entries_have_completion_senders(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            if matches!(state, CommitDataState::Loading(Some(_))) {
                anyhow::ensure!(
                    handler.completion_senders.contains_key(sha),
                    "await-result loading commit data for {sha} must have a completion sender"
                );
            }
        }

        Ok(())
    }

    fn verify_pending_requests_are_loading(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for sha in &handler.pending_requests {
            anyhow::ensure!(
                matches!(
                    repository.commit_data.get(sha),
                    Some(CommitDataState::Loading(_))
                ),
                "pending request for {sha} must correspond to loading commit data"
            );
        }

        Ok(())
    }

    fn verify_completion_senders_are_await_result_loading(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for sha in handler.completion_senders.keys() {
            anyhow::ensure!(
                matches!(
                    repository.commit_data.get(sha),
                    Some(CommitDataState::Loading(Some(_)))
                ),
                "completion sender for {sha} must correspond to await-result loading commit data"
            );
        }

        Ok(())
    }

    fn verify_completion_senders_are_pending(handler: &CommitDataHandler) -> anyhow::Result<()> {
        for sha in handler.completion_senders.keys() {
            anyhow::ensure!(
                handler.pending_requests.contains(sha),
                "completion sender for {sha} must also be tracked as pending"
            );
        }

        Ok(())
    }

    fn verify_non_await_result_loading_entries_have_no_completion_sender(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            if matches!(state, CommitDataState::Loading(None)) {
                anyhow::ensure!(
                    !handler.completion_senders.contains_key(sha),
                    "non-await-result loading commit data for {sha} must not have a completion sender"
                );
            }
        }

        Ok(())
    }

    fn verify_loaded_entries_are_not_pending(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            if matches!(state, CommitDataState::Loaded(_)) {
                anyhow::ensure!(
                    !handler.pending_requests.contains(sha),
                    "loaded commit data for {sha} must not still be pending"
                );
            }
        }

        Ok(())
    }

    fn verify_loaded_entries_have_no_completion_sender(
        repository: &Repository,
        handler: &CommitDataHandler,
    ) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            if matches!(state, CommitDataState::Loaded(_)) {
                anyhow::ensure!(
                    !handler.completion_senders.contains_key(sha),
                    "loaded commit data for {sha} must not keep a completion sender"
                );
            }
        }

        Ok(())
    }

    fn verify_closed_handler_invariants(repository: &Repository) -> anyhow::Result<()> {
        for (sha, state) in &repository.commit_data {
            anyhow::ensure!(
                !matches!(state, CommitDataState::Loading(_)),
                "closed handler must not keep loading commit data for {sha}"
            );
        }

        Ok(())
    }

    #[gpui::property_test(config = ProptestConfig {
        cases: 20,
        ..Default::default()
    })]
    async fn test_commit_data_random_invariants(
        #[strategy = any::<u64>()] seed: u64,
        #[strategy = gpui::proptest::collection::vec(0usize..2000, 1..200)] commit_indexes: Vec<
            usize,
        >,
        #[strategy = gpui::proptest::collection::vec(any::<bool>(), 1..200)] await_results: Vec<
            bool,
        >,
        #[strategy = gpui::proptest::collection::vec(0usize..2000, 0..200)] failing_commit_indexes: Vec<
            usize,
        >,
        #[strategy = gpui::proptest::collection::vec(0usize..2000, 0..200)] missing_commit_indexes: Vec<
            usize,
        >,
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let mut rng = StdRng::seed_from_u64(seed);

        let commit_shas = (0..2000).map(|_| Oid::random(&mut rng)).collect::<Vec<_>>();
        let failing_shas = failing_commit_indexes
            .into_iter()
            .map(|index| commit_shas[index % commit_shas.len()])
            .collect::<HashSet<_>>();
        let missing_shas = missing_commit_indexes
            .into_iter()
            .map(|index| commit_shas[index % commit_shas.len()])
            .collect::<HashSet<_>>();
        let commit_data = commit_shas
            .iter()
            .filter(|sha| !missing_shas.contains(sha))
            .map(|sha| {
                (
                    CommitData {
                        sha: *sha,
                        parents: SmallVec::new(),
                        author_name: SharedString::from(format!("Author {sha}")),
                        author_email: SharedString::from(format!("{sha}@example.com")),
                        commit_timestamp: rng.random_range(0..10_000),
                        subject: SharedString::from(format!("Subject {sha}")),
                        message: SharedString::from(format!("Subject {sha}\n\nBody for {sha}")),
                    },
                    failing_shas.contains(sha),
                )
            })
            .collect::<Vec<_>>();
        let expected_loaded_shas = commit_indexes
            .iter()
            .map(|index| commit_shas[index % commit_shas.len()])
            .filter(|sha| !failing_shas.contains(sha) && !missing_shas.contains(sha))
            .collect::<HashSet<_>>();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            Path::new("/project"),
            json!({
                ".git": {},
                "file.txt": "content",
            }),
        )
        .await;
        fs.set_commit_data(Path::new("/project/.git"), commit_data);

        let project = Project::test(fs.clone(), [Path::new("/project")], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;

        let repository = project.read_with(cx, |project, cx| {
            project
                .active_repository(cx)
                .expect("should have a repository")
        });

        cx.update(|cx| {
            cx.observe(&repository, |repo, cx| {
                verify_invariants(repo.read(cx))
                    .context("Invariant weren't held after a cx.notify")
                    .unwrap();
            })
        })
        .detach();

        let mut next_step = 0;
        while next_step < commit_indexes.len() {
            let remaining_steps = commit_indexes.len() - next_step;
            let chunk_size = rng.random_range(1..=remaining_steps.min(16));
            let chunk_end = next_step + chunk_size;

            for step in next_step..chunk_end {
                let sha = commit_shas[commit_indexes[step] % commit_shas.len()];
                let await_result = await_results[step % await_results.len()];

                repository.update(cx, |repository, cx| {
                    repository.fetch_commit_data(sha, await_result, cx);
                    verify_invariants(repository)
                        .with_context(|| {
                            format!(
                                "commit data invariant violation after step {} for sha {}",
                                step + 1,
                                sha,
                            )
                        })
                        .unwrap();
                });
            }

            cx.run_until_parked();
            repository.read_with(cx, |repository, _cx| {
                verify_invariants(repository)
                    .with_context(|| {
                        format!(
                            "commit data invariant violation after draining through step {}",
                            chunk_end,
                        )
                    })
                    .unwrap();
            });

            next_step = chunk_end;
        }

        cx.run_until_parked();
        repository.read_with(cx, |repository, _cx| {
            verify_invariants(repository)
                .with_context(|| "commit data invariant violation after final drain".to_string())
                .unwrap();

            let loaded_shas = repository
                .commit_data
                .iter()
                .filter_map(|(sha, state)| match state {
                    CommitDataState::Loaded(_) => Some(*sha),
                    CommitDataState::Loading(_) => None,
                })
                .collect::<HashSet<_>>();
            let missing_loaded_shas = expected_loaded_shas
                .difference(&loaded_shas)
                .copied()
                .collect::<Vec<_>>();
            let unexpected_loaded_shas = loaded_shas
                .difference(&expected_loaded_shas)
                .copied()
                .collect::<Vec<_>>();
            assert!(
                missing_loaded_shas.is_empty() && unexpected_loaded_shas.is_empty(),
                "loaded commit data SHAs after final drain did not match expectation. missing: {:?}, unexpected: {:?}",
                missing_loaded_shas,
                unexpected_loaded_shas,
            );
        });
    }

    fn repo_paths(paths: &[&str]) -> Vec<RepoPath> {
        paths.iter().map(repo_path).collect()
    }

    #[test]
    fn coalesce_repo_paths_keeps_root_only() {
        let coalesced = GitStore::coalesce_repo_paths(repo_paths(&["", "src", "src/lib.rs"]));

        assert_eq!(coalesced, repo_paths(&[""]));
    }

    #[test]
    fn limit_repo_paths_falls_back_to_root_above_threshold() {
        let at_limit = (0..MAX_SCOPED_STATUS_PATHS)
            .map(|index| repo_path(&format!("dir{index}/file.rs")))
            .collect::<Vec<_>>();
        assert_eq!(GitStore::limit_repo_paths(at_limit.clone()), at_limit);

        let over_limit = (0..=MAX_SCOPED_STATUS_PATHS)
            .map(|index| repo_path(&format!("dir{index}/file.rs")))
            .collect::<Vec<_>>();
        assert_eq!(GitStore::limit_repo_paths(over_limit), repo_paths(&[""]));
    }

    #[test]
    fn coalesce_repo_paths_keeps_existing_ancestors() {
        let coalesced = GitStore::coalesce_repo_paths(repo_paths(&[
            "src",
            "src/lib.rs",
            "src/nested/file.rs",
            "tests/test.rs",
        ]));

        assert_eq!(coalesced, repo_paths(&["src", "tests/test.rs"]));
    }

    #[gpui::test]
    async fn test_rescan_after_global_config_write(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            util::path!("/project"),
            json!({
                ".git": {},
                "a.txt": "a",
            }),
        )
        .await;
        let projects = [
            Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await,
            Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await,
        ];
        cx.run_until_parked();
        let repositories = projects.each_ref().map(|project| {
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap())
        });
        let statuses = |cx: &mut TestAppContext| {
            repositories.each_ref().map(|repository| {
                repository.read_with(cx, |repository, _| {
                    repository
                        .status()
                        .map(|entry| entry.status)
                        .collect::<Vec<_>>()
                })
            })
        };
        assert_eq!(
            statuses(cx),
            [[FileStatus::Untracked], [FileStatus::Untracked]]
        );

        fs.with_git_state(Path::new(util::path!("/project/.git")), false, |state| {
            state
                .head_contents
                .insert(repo_path("a.txt"), b"a".to_vec());
            state
                .index_contents
                .insert(repo_path("a.txt"), b"a".to_vec());
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            statuses(cx),
            [[FileStatus::Untracked], [FileStatus::Untracked]]
        );

        cx.update(GitStore::rescan_after_global_config_write);
        cx.run_until_parked();
        assert_eq!(statuses(cx), [Vec::new(), Vec::new()]);
    }

    #[gpui::test]
    async fn test_open_commit_buffer_when_repository_fails_to_open(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.background_executor.clone());
        fs.insert_tree(
            util::path!("/project"),
            json!({
                ".git": "gitdir: ./missing\n",
                "a.txt": "a",
            }),
        )
        .await;
        let project = Project::test(fs.clone(), [Path::new(util::path!("/project"))], cx).await;
        cx.run_until_parked();
        let repository =
            project.read_with(cx, |project, cx| project.active_repository(cx).unwrap());
        let buffer_store = project.read_with(cx, |project, _| project.buffer_store().clone());
        let buffer = repository
            .update(cx, |repository, cx| {
                repository.open_commit_buffer(None, buffer_store, cx)
            })
            .await
            .unwrap();
        assert_eq!(buffer, None);
    }

    #[test]
    fn test_git_xdg_config_path() {
        let default_path = home_dir().join(".config").join("git").join("config");
        assert_eq!(
            [
                Some(OsString::from(util::path!("/xdg"))),
                Some(OsString::new()),
                None,
            ]
            .map(git_xdg_config_path),
            [
                Path::new(util::path!("/xdg")).join("git").join("config"),
                default_path.clone(),
                default_path,
            ],
        );
    }

    #[test]
    fn coalesce_repo_paths_does_not_invent_missing_parents() {
        let coalesced = GitStore::coalesce_repo_paths(repo_paths(&[
            "submodule/a.txt",
            "submodule/nested/b.txt",
            "top_level.rs",
        ]));

        assert_eq!(
            coalesced,
            repo_paths(&["submodule/a.txt", "submodule/nested/b.txt", "top_level.rs"])
        );
    }
}

/// This snapshot computes the repository state on the foreground thread while
/// running the git commands on the background thread. We update branch, head,
/// remotes, and worktrees first so the UI can react sooner, then compute file
/// state and emit those events immediately after.
async fn compute_snapshot(
    this: Entity<Repository>,
    backend: Arc<dyn GitRepository>,
    cx: &mut AsyncApp,
) -> RepositorySnapshot {
    log::debug!("starting compute snapshot");

    let (id, work_directory_abs_path, prev_snapshot) = this.update(cx, |this, _| {
        this.paths_needing_status_update.clear();
        (
            this.id,
            this.work_directory_abs_path.clone(),
            this.snapshot.clone(),
        )
    });

    let branches_future = {
        let backend = backend.clone();
        async move { backend.branches().await.log_err().unwrap_or_default() }
    };
    let head_commit_future = {
        let backend = backend.clone();
        async move { backend.show("HEAD".to_string()).await.ok() }
    };
    let worktrees_future = {
        let backend = backend.clone();
        async move { backend.worktrees().await.log_err().unwrap_or_default() }
    };
    let (branches, head_commit, all_worktrees) =
        futures::future::join3(branches_future, head_commit_future, worktrees_future).await;
    log::debug!("fetched branches, head commit, worktrees");

    let BranchesScanResult {
        branches,
        error: branch_list_error,
        remote_default_branch,
    } = branches;
    let branch = branches.iter().find(|branch| branch.is_head).cloned();
    let branch_list: Arc<[Branch]> = branches.into();

    let linked_worktrees: Arc<[GitWorktree]> = all_worktrees
        .into_iter()
        .filter(|wt| wt.path != *work_directory_abs_path)
        .collect();

    let mut remote_urls = backend.remote_urls().await;
    let remote_origin_url = remote_urls.remove("origin");
    let remote_upstream_url = remote_urls.remove("upstream");

    log::debug!("fetched remotes");

    let snapshot = this.update(cx, |this, cx| {
        let head_changed =
            branch != this.snapshot.branch || head_commit != this.snapshot.head_commit;
        let branch_list_changed = *branch_list != *this.snapshot.branch_list;
        let branch_list_error_changed = branch_list_error != this.snapshot.branch_list_error;
        let worktrees_changed = *linked_worktrees != *this.snapshot.linked_worktrees;

        this.snapshot = RepositorySnapshot {
            id,
            work_directory_abs_path,
            branch,
            branch_list: branch_list.clone(),
            branch_list_error,
            head_commit,
            remote_origin_url,
            remote_upstream_url,
            remote_default_branch,
            linked_worktrees,
            scan_id: prev_snapshot.scan_id + 1,
            ..prev_snapshot
        };

        if head_changed {
            cx.emit(RepositoryEvent::HeadChanged);
        }

        if branch_list_changed || branch_list_error_changed {
            cx.emit(RepositoryEvent::BranchListChanged);
        }

        if worktrees_changed {
            cx.emit(RepositoryEvent::GitWorktreeListChanged);
        }

        this.snapshot.clone()
    });

    let statuses_future = {
        let backend = backend.clone();
        async move {
            backend
                .status(&[RepoPath::from_rel_path(
                    &RelPath::new(".".as_ref(), PathStyle::local()).unwrap(),
                )])
                .await
                .log_err()
                .unwrap_or_default()
        }
    };
    let diff_stats_future = {
        let snapshot = snapshot.clone();
        let backend = backend.clone();
        async move {
            if snapshot.head_commit.is_some() {
                futures::future::join3(
                    backend.diff_stat(DiffStatType::HeadToWorktree, &[]),
                    backend.diff_stat(DiffStatType::HeadToIndex, &[]),
                    backend.diff_stat(DiffStatType::IndexToWorktree, &[]),
                )
                .await
            } else {
                (
                    Ok(status::GitDiffStat::default()),
                    Ok(status::GitDiffStat::default()),
                    Ok(status::GitDiffStat::default()),
                )
            }
        }
    };
    let stash_entries_future = {
        let backend = backend.clone();
        async move { backend.stash_entries().await.log_err().unwrap_or_default() }
    };

    let (statuses, diff_stats, stash_entries) =
        futures::future::join3(statuses_future, diff_stats_future, stash_entries_future).await;
    let (diff_stats, staged_diff_stats, unstaged_diff_stats) = diff_stats;
    let diff_stats = diff_stats.log_err().unwrap_or_default();
    let staged_diff_stats = staged_diff_stats.log_err().unwrap_or_default();
    let unstaged_diff_stats = unstaged_diff_stats.log_err().unwrap_or_default();
    log::debug!("fetched statuses, diff stats, stash entries");

    let diff_stat_map: HashMap<&RepoPath, DiffStat> =
        diff_stats.entries.iter().map(|(p, s)| (p, *s)).collect();
    let staged_diff_stat_map: HashMap<&RepoPath, DiffStat> = staged_diff_stats
        .entries
        .iter()
        .map(|(p, s)| (p, *s))
        .collect();
    let unstaged_diff_stat_map: HashMap<&RepoPath, DiffStat> = unstaged_diff_stats
        .entries
        .iter()
        .map(|(p, s)| (p, *s))
        .collect();
    let mut conflicted_paths = Vec::new();
    let statuses_by_path = SumTree::from_iter(
        statuses.entries.iter().map(|(repo_path, status)| {
            if status.is_conflicted() {
                conflicted_paths.push(repo_path.clone());
            }
            StatusEntry {
                repo_path: repo_path.clone(),
                status: *status,
                diff_stat: diff_stat_map.get(repo_path).copied(),
                staged_diff_stat: staged_diff_stat_map.get(repo_path).copied(),
                unstaged_diff_stat: unstaged_diff_stat_map.get(repo_path).copied(),
            }
        }),
        (),
    );

    let (merge_details, conflicts_changed) = cx
        .background_spawn({
            let backend = backend.clone();
            let mut merge_details = snapshot.merge.clone();
            async move {
                let conflicts_changed = merge_details.update(&backend, conflicted_paths).await;
                (merge_details, conflicts_changed)
            }
        })
        .await;
    log::debug!("new merge details: {merge_details:?}");

    this.update(cx, |this, cx| {
        if conflicts_changed || statuses_by_path != this.snapshot.statuses_by_path {
            cx.emit(RepositoryEvent::StatusesChanged);
        }
        if stash_entries != this.snapshot.stash_entries {
            cx.emit(RepositoryEvent::StashEntriesChanged);
        }

        this.snapshot.scan_id += 1;
        this.snapshot.merge = merge_details;
        this.snapshot.statuses_by_path = statuses_by_path;
        this.snapshot.stash_entries = stash_entries;

        this.snapshot.clone()
    })
}

fn status_from_proto(
    simple_status: i32,
    status: Option<proto::GitFileStatus>,
) -> anyhow::Result<FileStatus> {
    use proto::git_file_status::Variant;

    let Some(variant) = status.and_then(|status| status.variant) else {
        let code = proto::GitStatus::try_from(simple_status)
            .ok()
            .with_context(|| format!("Invalid git status code: {simple_status}"))?;
        let result = match code {
            proto::GitStatus::Added => TrackedStatus {
                worktree_status: StatusCode::Added,
                index_status: StatusCode::Unmodified,
            }
            .into(),
            proto::GitStatus::Modified => TrackedStatus {
                worktree_status: StatusCode::Modified,
                index_status: StatusCode::Unmodified,
            }
            .into(),
            proto::GitStatus::Conflict => UnmergedStatus {
                first_head: UnmergedStatusCode::Updated,
                second_head: UnmergedStatusCode::Updated,
            }
            .into(),
            proto::GitStatus::Deleted => TrackedStatus {
                worktree_status: StatusCode::Deleted,
                index_status: StatusCode::Unmodified,
            }
            .into(),
            _ => anyhow::bail!("Invalid code for simple status: {simple_status}"),
        };
        return Ok(result);
    };

    let result = match variant {
        Variant::Untracked(_) => FileStatus::Untracked,
        Variant::Ignored(_) => FileStatus::Ignored,
        Variant::Unmerged(unmerged) => {
            let [first_head, second_head] =
                [unmerged.first_head, unmerged.second_head].map(|head| {
                    let code = proto::GitStatus::try_from(head)
                        .ok()
                        .with_context(|| format!("Invalid git status code: {head}"))?;
                    let result = match code {
                        proto::GitStatus::Added => UnmergedStatusCode::Added,
                        proto::GitStatus::Updated => UnmergedStatusCode::Updated,
                        proto::GitStatus::Deleted => UnmergedStatusCode::Deleted,
                        _ => anyhow::bail!("Invalid code for unmerged status: {code:?}"),
                    };
                    Ok(result)
                });
            let [first_head, second_head] = [first_head?, second_head?];
            UnmergedStatus {
                first_head,
                second_head,
            }
            .into()
        }
        Variant::Tracked(tracked) => {
            let [index_status, worktree_status] = [tracked.index_status, tracked.worktree_status]
                .map(|status| {
                    let code = proto::GitStatus::try_from(status)
                        .ok()
                        .with_context(|| format!("Invalid git status code: {status}"))?;
                    let result = match code {
                        proto::GitStatus::Modified => StatusCode::Modified,
                        proto::GitStatus::TypeChanged => StatusCode::TypeChanged,
                        proto::GitStatus::Added => StatusCode::Added,
                        proto::GitStatus::Deleted => StatusCode::Deleted,
                        proto::GitStatus::Renamed => StatusCode::Renamed,
                        proto::GitStatus::Copied => StatusCode::Copied,
                        proto::GitStatus::Unmodified => StatusCode::Unmodified,
                        _ => anyhow::bail!("Invalid code for tracked status: {code:?}"),
                    };
                    Ok(result)
                });
            let [index_status, worktree_status] = [index_status?, worktree_status?];
            TrackedStatus {
                index_status,
                worktree_status,
            }
            .into()
        }
    };
    Ok(result)
}

fn status_to_proto(status: FileStatus) -> proto::GitFileStatus {
    use proto::git_file_status::{Tracked, Unmerged, Variant};

    let variant = match status {
        FileStatus::Untracked => Variant::Untracked(Default::default()),
        FileStatus::Ignored => Variant::Ignored(Default::default()),
        FileStatus::Unmerged(UnmergedStatus {
            first_head,
            second_head,
        }) => Variant::Unmerged(Unmerged {
            first_head: unmerged_status_to_proto(first_head),
            second_head: unmerged_status_to_proto(second_head),
        }),
        FileStatus::Tracked(TrackedStatus {
            index_status,
            worktree_status,
        }) => Variant::Tracked(Tracked {
            index_status: tracked_status_to_proto(index_status),
            worktree_status: tracked_status_to_proto(worktree_status),
        }),
    };
    proto::GitFileStatus {
        variant: Some(variant),
    }
}

fn unmerged_status_to_proto(code: UnmergedStatusCode) -> i32 {
    match code {
        UnmergedStatusCode::Added => proto::GitStatus::Added as _,
        UnmergedStatusCode::Deleted => proto::GitStatus::Deleted as _,
        UnmergedStatusCode::Updated => proto::GitStatus::Updated as _,
    }
}

fn tracked_status_to_proto(code: StatusCode) -> i32 {
    match code {
        StatusCode::Added => proto::GitStatus::Added as _,
        StatusCode::Deleted => proto::GitStatus::Deleted as _,
        StatusCode::Modified => proto::GitStatus::Modified as _,
        StatusCode::Renamed => proto::GitStatus::Renamed as _,
        StatusCode::TypeChanged => proto::GitStatus::TypeChanged as _,
        StatusCode::Copied => proto::GitStatus::Copied as _,
        StatusCode::Unmodified => proto::GitStatus::Unmodified as _,
    }
}
